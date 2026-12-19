//! aarch64 frontend: decode classification and JIT round-trip tests.

use cranelift::prelude::*;
use cranelift_codegen::ir::{Function, UserFuncName};
use cranelift_codegen::settings;
use microlift::arch::ControlFlowKind;
use microlift::arch::aarch64::Lifter64;
use microlift::arch::aarch64::context::Aarch64RegisterContext;
use microlift::arch::aarch64::decode::{control_flow, decode_region};
use microlift::backend::CraneliftBackend;
use microlift::context::ExitReason;
use microlift::core::LifterConfig;
use microlift::os::get_host_calling_conv;

const BASE: u64 = 0x1000;

fn run(bytes: &[u8], ctx: Aarch64RegisterContext) -> Aarch64RegisterContext {
    run_with_config(bytes, ctx, LifterConfig::default())
}

fn run_with_config(
    bytes: &[u8],
    mut ctx: Aarch64RegisterContext,
    config: LifterConfig,
) -> Aarch64RegisterContext {
    let mut flag_builder = settings::builder();
    flag_builder.set("use_colocated_libcalls", "false").unwrap();
    flag_builder.set("is_pic", "false").unwrap();

    let mut func = Function::with_name_signature(
        UserFuncName::user(0, 0),
        Signature::new(get_host_calling_conv()),
    );
    func.signature.params.push(AbiParam::new(types::I64));

    let mut func_ctx = cranelift_frontend::FunctionBuilderContext::new();
    let builder = cranelift_frontend::FunctionBuilder::new(&mut func, &mut func_ctx);
    let mut lifter = Lifter64::with_config(builder, config);

    if ctx.image_base == 0 {
        ctx.image_base = BASE;
    }
    ctx.pc = ctx.image_base;

    lifter.lift(bytes, BASE).expect("lifting failed");

    let mut backend = CraneliftBackend::new().expect("backend init failed");
    drop(lifter);
    let code_ptr = backend.compile(func).expect("compilation failed");

    let f: fn(*mut Aarch64RegisterContext) = unsafe { std::mem::transmute(code_ptr) };
    f(&mut ctx);
    ctx
}

// Little-endian A64 encodings.
const MOVZ_X0_42: [u8; 4] = [0x40, 0x05, 0x80, 0xD2]; // movz x0, #42
const MOVZ_X0_10: [u8; 4] = [0x40, 0x01, 0x80, 0xD2]; // movz x0, #10
const MOVZ_X1_20: [u8; 4] = [0x81, 0x02, 0x80, 0xD2]; // movz x1, #20
const MOVZ_X0_5: [u8; 4] = [0xA0, 0x00, 0x80, 0xD2]; // movz x0, #5
const MOVZ_X1_3: [u8; 4] = [0x61, 0x00, 0x80, 0xD2]; // movz x1, #3
const MOVZ_X0_7: [u8; 4] = [0xE0, 0x00, 0x80, 0xD2]; // movz x0, #7
const MOVZ_X1_7: [u8; 4] = [0xE1, 0x00, 0x80, 0xD2]; // movz x1, #7
const MOVZ_X0_0: [u8; 4] = [0x00, 0x00, 0x80, 0xD2]; // movz x0, #0
const ADD_X2_X0_X1: [u8; 4] = [0x02, 0x00, 0x01, 0x8B]; // add x2, x0, x1
const SUBS_X2_X0_X1: [u8; 4] = [0x02, 0x00, 0x01, 0xEB]; // subs x2, x0, x1
const SUBS_XZR_X0_X1: [u8; 4] = [0x1F, 0x00, 0x01, 0xEB]; // cmp x0, x1
const BEQ_PLUS8: [u8; 4] = [0x40, 0x00, 0x00, 0x54]; // b.eq #+8
const RET: [u8; 4] = [0xC0, 0x03, 0x5F, 0xD6]; // ret

const STR_X0_SP: [u8; 4] = [0xE0, 0x03, 0x00, 0xF9]; // str x0, [sp]
const LDR_X1_SP: [u8; 4] = [0xE1, 0x03, 0x40, 0xF9]; // ldr x1, [sp]

const PACIASP: [u8; 4] = [0x3F, 0x23, 0x03, 0xD5]; // paciasp
const AUTIASP: [u8; 4] = [0xBF, 0x23, 0x03, 0xD5]; // autiasp
const STP_X0_X1_SP: [u8; 4] = [0xE0, 0x07, 0x00, 0xA9]; // stp x0, x1, [sp]
const BLR_X0: [u8; 4] = [0x00, 0x00, 0x3F, 0xD6]; // blr x0
const ADRP_X0_1: [u8; 4] = [0x00, 0x00, 0x00, 0xB0]; // adrp x0, #0x1000 (1 page)
const TBZ_X0_0_PLUS8: [u8; 4] = [0x40, 0x00, 0x00, 0x36]; // tbz w0, #0, #+8
const TST_X0_X1: [u8; 4] = [0x1F, 0x00, 0x01, 0xEA]; // tst x0, x1 (ands xzr, x0, x1)
const CSEL_X2_X0_X1_EQ: [u8; 4] = [0x02, 0x00, 0x81, 0x9A]; // csel x2, x0, x1, eq

const CBZ_X0_PLUS8: [u8; 4] = [0x40, 0x00, 0x00, 0xB4]; // cbz x0, #+8
const CBNZ_X0_PLUS8: [u8; 4] = [0x40, 0x00, 0x00, 0xB5]; // cbnz x0, #+8
const MUL_X2_X0_X1: [u8; 4] = [0x02, 0x7C, 0x01, 0x9B]; // mul x2, x0, x1
const MADD_X2_X0_X1_X3: [u8; 4] = [0x02, 0x0C, 0x01, 0x9B]; // madd x2, x0, x1, x3
const MSUB_X2_X0_X1_X3: [u8; 4] = [0x02, 0x8C, 0x01, 0x9B]; // msub x2, x0, x1, x3
const UDIV_X2_X0_X1: [u8; 4] = [0x02, 0x08, 0xC1, 0x9A]; // udiv x2, x0, x1
const SDIV_X2_X0_X1: [u8; 4] = [0x02, 0x0C, 0xC1, 0x9A]; // sdiv x2, x0, x1
const LSLV_X2_X0_X1: [u8; 4] = [0x02, 0x20, 0xC1, 0x9A]; // lslv x2, x0, x1
const LSRV_X2_X0_X1: [u8; 4] = [0x02, 0x24, 0xC1, 0x9A]; // lsrv x2, x0, x1
const ASRV_X2_X0_X1: [u8; 4] = [0x02, 0x28, 0xC1, 0x9A]; // asrv x2, x0, x1
const RORV_X2_X0_X1: [u8; 4] = [0x02, 0x2C, 0xC1, 0x9A]; // rorv x2, x0, x1
const LDP_X0_X1_SP: [u8; 4] = [0xE0, 0x07, 0x40, 0xA9]; // ldp x0, x1, [sp]
const CSINC_X2_X0_X1_EQ: [u8; 4] = [0x02, 0x04, 0x81, 0x9A]; // csinc x2, x0, x1, eq
const CSINV_X2_X0_X1_EQ: [u8; 4] = [0x02, 0x00, 0x81, 0xDA]; // csinv x2, x0, x1, eq
const CSNEG_X2_X0_X1_EQ: [u8; 4] = [0x02, 0x04, 0x81, 0xDA]; // csneg x2, x0, x1, eq
const CLZ_X0_X1: [u8; 4] = [0x20, 0x10, 0xC0, 0xDA]; // clz x0, x1
const RBIT_X0_X1: [u8; 4] = [0x20, 0x00, 0xC0, 0xDA]; // rbit x0, x1
const REV_X0_X1: [u8; 4] = [0x20, 0x0C, 0xC0, 0xDA]; // rev x0, x1
const ADR_X0_PLUS8: [u8; 4] = [0x40, 0x00, 0x00, 0x10]; // adr x0, #+8
const MVN_X0_X1: [u8; 4] = [0xE0, 0x03, 0x21, 0xAA]; // mvn x0, x1 (orn x0, xzr, x1)
const BIC_X2_X0_X1: [u8; 4] = [0x02, 0x00, 0x21, 0x8A]; // bic x2, x0, x1

fn program(parts: &[[u8; 4]]) -> Vec<u8> {
    parts.iter().flatten().copied().collect()
}

#[test]
fn decode_movz_and_ret() {
    let bytes = program(&[MOVZ_X0_42, RET]);
    let insts = decode_region(&bytes, BASE);
    assert_eq!(insts.len(), 2);
    assert!(insts[0].valid);
    assert_eq!(insts[0].ip, BASE);
    assert_eq!(insts[1].ip, BASE + 4);
    assert_eq!(control_flow(&insts[0]).kind, ControlFlowKind::Fallthrough);
    assert_eq!(control_flow(&insts[1]).kind, ControlFlowKind::Ret);
}

#[test]
fn decode_conditional_branch_target() {
    let bytes = program(&[
        MOVZ_X0_7,
        MOVZ_X1_7,
        SUBS_XZR_X0_X1,
        BEQ_PLUS8,
        MOVZ_X0_0,
        RET,
    ]);
    let insts = decode_region(&bytes, BASE);
    let beq = &insts[3];
    let cf = control_flow(beq);
    assert_eq!(cf.kind, ControlFlowKind::CondBranch);
    assert_eq!(cf.static_targets, vec![BASE + 0x14]);
}

#[test]
fn movz_ret() {
    let ctx = run(
        &program(&[MOVZ_X0_42, RET]),
        Aarch64RegisterContext::default(),
    );
    assert_eq!(ctx.x[0], 42);
    assert_eq!(ctx.exit_reason, ExitReason::Return as u32);
}

#[test]
fn add_three_regs() {
    let bytes = program(&[MOVZ_X0_10, MOVZ_X1_20, ADD_X2_X0_X1, RET]);
    let ctx = run(&bytes, Aarch64RegisterContext::default());
    assert_eq!(ctx.x[0], 10);
    assert_eq!(ctx.x[1], 20);
    assert_eq!(ctx.x[2], 30);
}

#[test]
fn addsub_extends_register_before_shifting() {
    for (op, x22, result, carry) in [
        ([0x20, 0x48, 0x36, 0xAB], 0x1_0000_0003, 22, 0), // adds x0, x1, w22, uxtw #2
        ([0x20, 0xC4, 0x36, 0xAB], 0xFFFF_FFFD, 4, 1),    // adds x0, x1, w22, sxtw #1
        ([0x20, 0x84, 0x36, 0x2B], 0x1FD, 4, 1),          // adds w0, w1, w22, sxtb #1
        ([0x20, 0xE4, 0x36, 0x2B], 0x1_FFFF_FFFD, 4, 1),  // adds w0, w1, w22, sxtx #1
        ([0x20, 0x24, 0x36, 0xEB], 0xFFFF_0003, 4, 1),    // subs x0, x1, w22, uxth #1
    ] {
        let mut ctx = Aarch64RegisterContext::default();
        ctx.x[1] = 10;
        ctx.x[22] = x22;
        let ctx = run(&program(&[op, RET]), ctx);
        assert_eq!((ctx.x[0], ctx.c), (result, carry));
    }
}

#[test]
fn subs_sets_flags() {
    // No borrow: C=1.
    let bytes = program(&[MOVZ_X0_5, MOVZ_X1_3, SUBS_X2_X0_X1, RET]);
    let ctx = run(&bytes, Aarch64RegisterContext::default());
    assert_eq!(ctx.x[2], 2);
    assert_eq!(ctx.n, 0);
    assert_eq!(ctx.z, 0);
    assert_eq!(ctx.c, 1);
    assert_eq!(ctx.vf, 0);
}

#[test]
fn conditional_branch_taken() {
    let bytes = program(&[
        MOVZ_X0_7,
        MOVZ_X1_7,
        SUBS_XZR_X0_X1,
        BEQ_PLUS8,
        MOVZ_X0_0,
        RET,
    ]);
    let ctx = run(&bytes, Aarch64RegisterContext::default());
    assert_eq!(ctx.z, 1);
    assert_eq!(ctx.x[0], 7);
    assert_eq!(ctx.exit_reason, ExitReason::Return as u32);
}

#[test]
fn ldr_literal_uses_relocated_instruction_pc() {
    let image = [0, 0x1020_3040_1020_3040u64, 0, 0, 0x1234_5678_9ABC_DEF0];
    let mut ctx = Aarch64RegisterContext::default();
    ctx.image_base = image[2..].as_ptr() as u64;
    ctx.x[1] = u64::MAX;
    let bytes = program(&[
        [0x80, 0x00, 0x00, 0x58], // ldr x0, .+16
        [0xA1, 0xFF, 0xFF, 0x18], // ldr w1, .-12
        RET,
    ]);
    let ctx = run(&bytes, ctx);
    assert_eq!(ctx.x[0], image[4]);
    assert_eq!(ctx.x[1], 0x1020_3040);
}

#[test]
fn store_then_load_roundtrip() {
    let mut stack = [0u64; 64];
    let sp = stack.as_mut_ptr() as u64 + 256;
    let mut ctx = Aarch64RegisterContext::default();
    ctx.sp = sp;
    let bytes = program(&[MOVZ_X0_42, STR_X0_SP, LDR_X1_SP, RET]);
    let ctx = run(&bytes, ctx);
    assert_eq!(ctx.x[0], 42);
    assert_eq!(ctx.x[1], 42);
    assert_eq!(stack[32], 42); // sp pointed at stack[32]
}

#[test]
fn ldr_scales_extended_register_offsets() {
    let words: [u64; 17] = std::array::from_fn(|i| i as u64);
    for (ldr, index, expected) in [
        ([0x20, 0x58, 0x62, 0xF8], 8, 16), // ldr x0, [x1, w2, uxtw #3]
        ([0x20, 0xD8, 0x62, 0xF8], -8, 0), // ldr x0, [x1, w2, sxtw #3]
        ([0x20, 0xF8, 0x62, 0xF8], -8, 0), // ldr x0, [x1, x2, sxtx #3]
    ] {
        let mut ctx = Aarch64RegisterContext::default();
        ctx.x[1] = words.as_ptr().wrapping_add(8) as u64;
        ctx.x[2] = index as u64;
        assert_eq!(run(&program(&[ldr, RET]), ctx).x[0], expected);
    }
}

#[test]
fn paciasp_autiasp_are_noops() {
    // PAC is not enforced: sign/authenticate is identity.
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[30] = 0xDEAD_BEEF;
    let ctx = run(&program(&[PACIASP, MOVZ_X0_42, AUTIASP, RET]), ctx);
    assert_eq!(ctx.x[30], 0xDEAD_BEEF);
    assert_eq!(ctx.x[0], 42);
}

#[test]
fn stp_stores_register_pair() {
    let mut stack = [0u64; 64];
    let sp = stack.as_mut_ptr() as u64 + 256;
    let mut ctx = Aarch64RegisterContext::default();
    ctx.sp = sp;
    let bytes = program(&[MOVZ_X0_42, MOVZ_X1_20, STP_X0_X1_SP, RET]);
    let _ = run(&bytes, ctx);
    assert_eq!(stack[32], 42); // sp pointed at stack[32]
    assert_eq!(stack[33], 20);
}

#[test]
fn adrp_forms_page_address() {
    // adrp masks PC to the page.
    let ctx = run(
        &program(&[ADRP_X0_1, RET]),
        Aarch64RegisterContext::default(),
    );
    assert_eq!(ctx.x[0], 0x2000);
}

#[test]
fn blr_exits_indirect_with_link() {
    let ctx = run(
        &program(&[MOVZ_X0_42, BLR_X0]),
        Aarch64RegisterContext::default(),
    );
    assert_eq!(ctx.exit_reason, ExitReason::IndirectCall as u32);
    assert_eq!(ctx.imported_function_va, 42);
    assert_eq!(ctx.x[30], BASE + 8); // return address = instruction after BLR
    assert_eq!(ctx.pc, BASE + 8);
}

#[test]
fn tbz_taken_when_bit_clear() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 4;
    let ctx = run(&program(&[TBZ_X0_0_PLUS8, MOVZ_X0_0, RET]), ctx);
    assert_eq!(ctx.x[0], 4);
}

#[test]
fn tbz_not_taken_when_bit_set() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 5;
    let ctx = run(&program(&[TBZ_X0_0_PLUS8, MOVZ_X0_0, RET]), ctx);
    assert_eq!(ctx.x[0], 0);
}

#[test]
fn tst_nonzero_clears_carry_and_overflow() {
    // C and V are cleared.
    let mut ctx = Aarch64RegisterContext::default();
    ctx.c = 1;
    ctx.vf = 1;
    let ctx = run(&program(&[MOVZ_X0_7, MOVZ_X1_7, TST_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[0], 7); // result discarded, x0 unchanged
    assert_eq!(ctx.z, 0);
    assert_eq!(ctx.n, 0);
    assert_eq!(ctx.c, 0);
    assert_eq!(ctx.vf, 0);
}

#[test]
fn tst_zero_sets_zero_flag() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 8;
    ctx.x[1] = 7;
    let ctx = run(&program(&[TST_X0_X1, RET]), ctx);
    assert_eq!(ctx.z, 1);
    assert_eq!(ctx.n, 0);
}

#[test]
fn csel_picks_first_when_cond_true() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.z = 1;
    let ctx = run(
        &program(&[MOVZ_X0_10, MOVZ_X1_20, CSEL_X2_X0_X1_EQ, RET]),
        ctx,
    );
    assert_eq!(ctx.x[2], 10);
}

#[test]
fn csel_picks_second_when_cond_false() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.z = 0;
    let ctx = run(
        &program(&[MOVZ_X0_10, MOVZ_X1_20, CSEL_X2_X0_X1_EQ, RET]),
        ctx,
    );
    assert_eq!(ctx.x[2], 20);
}

#[test]
fn conditional_branch_not_taken() {
    let bytes = program(&[
        MOVZ_X0_5,
        MOVZ_X1_3,
        SUBS_XZR_X0_X1,
        BEQ_PLUS8,
        MOVZ_X0_0,
        RET,
    ]);
    let ctx = run(&bytes, Aarch64RegisterContext::default());
    assert_eq!(ctx.z, 0);
    assert_eq!(ctx.x[0], 0);
}

#[test]
fn decode_cbz_is_cond_branch() {
    let bytes = program(&[CBZ_X0_PLUS8, MOVZ_X0_0, RET]);
    let insts = decode_region(&bytes, BASE);
    let cf = control_flow(&insts[0]);
    assert_eq!(cf.kind, ControlFlowKind::CondBranch);
    assert_eq!(cf.static_targets, vec![BASE + 8]);
}

#[test]
fn cbz_taken_when_zero() {
    let bytes = program(&[CBZ_X0_PLUS8, MOVZ_X0_42, RET]);
    let ctx = run(&bytes, Aarch64RegisterContext::default());
    assert_eq!(ctx.x[0], 0);
}

#[test]
fn cbz_not_taken_when_nonzero() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 9;
    let ctx = run(&program(&[CBZ_X0_PLUS8, MOVZ_X0_42, RET]), ctx);
    assert_eq!(ctx.x[0], 42);
}

#[test]
fn cbnz_taken_when_nonzero() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 7;
    let ctx = run(&program(&[CBNZ_X0_PLUS8, MOVZ_X0_42, RET]), ctx);
    assert_eq!(ctx.x[0], 7);
}

#[test]
fn mul_multiplies() {
    let bytes = program(&[MOVZ_X0_7, MOVZ_X1_3, MUL_X2_X0_X1, RET]);
    let ctx = run(&bytes, Aarch64RegisterContext::default());
    assert_eq!(ctx.x[2], 21);
}

#[test]
fn madd_multiply_accumulate() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 7;
    ctx.x[1] = 3;
    ctx.x[3] = 100;
    let ctx = run(&program(&[MADD_X2_X0_X1_X3, RET]), ctx);
    assert_eq!(ctx.x[2], 121);
}

#[test]
fn msub_multiply_subtract() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 7;
    ctx.x[1] = 3;
    ctx.x[3] = 100;
    let ctx = run(&program(&[MSUB_X2_X0_X1_X3, RET]), ctx);
    assert_eq!(ctx.x[2], 79);
}

#[test]
fn udiv_divides() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 20;
    ctx.x[1] = 3;
    let ctx = run(&program(&[UDIV_X2_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[2], 6);
}

#[test]
fn udiv_by_zero_yields_zero() {
    // A64 divide-by-zero yields 0.
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 20;
    ctx.x[1] = 0;
    let ctx = run(&program(&[UDIV_X2_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[2], 0);
}

#[test]
fn sdiv_rounds_toward_zero() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = (-7i64) as u64;
    ctx.x[1] = 2;
    let ctx = run(&program(&[SDIV_X2_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[2] as i64, -3);
}

#[test]
fn sdiv_by_zero_yields_zero() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = (-7i64) as u64;
    ctx.x[1] = 0;
    let ctx = run(&program(&[SDIV_X2_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[2], 0);
}

#[test]
fn sdiv_int_min_over_neg_one_no_trap() {
    // INT_MIN / -1 yields INT_MIN, no trap.
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = i64::MIN as u64;
    ctx.x[1] = (-1i64) as u64;
    let ctx = run(&program(&[SDIV_X2_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[2] as i64, i64::MIN);
}

#[test]
fn lslv_shifts_left() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 1;
    ctx.x[1] = 4;
    let ctx = run(&program(&[LSLV_X2_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[2], 16);
}

#[test]
fn lsrv_shifts_right() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 0x80;
    ctx.x[1] = 3;
    let ctx = run(&program(&[LSRV_X2_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[2], 0x10);
}

#[test]
fn asrv_arithmetic_shift_preserves_sign() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = (-16i64) as u64;
    ctx.x[1] = 2;
    let ctx = run(&program(&[ASRV_X2_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[2] as i64, -4);
}

#[test]
fn rorv_rotates_right() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 0x1;
    ctx.x[1] = 4;
    let ctx = run(&program(&[RORV_X2_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[2], 0x1000_0000_0000_0000);
}

#[test]
fn ldp_loads_register_pair() {
    let mut stack = [0u64; 64];
    stack[32] = 0xAAAA;
    stack[33] = 0xBBBB;
    let sp = stack.as_mut_ptr() as u64 + 256;
    let mut ctx = Aarch64RegisterContext::default();
    ctx.sp = sp;
    let ctx = run(&program(&[LDP_X0_X1_SP, RET]), ctx);
    assert_eq!(ctx.x[0], 0xAAAA);
    assert_eq!(ctx.x[1], 0xBBBB);
}

#[test]
fn stp_ldp_roundtrip() {
    let mut stack = [0u64; 64];
    let sp = stack.as_mut_ptr() as u64 + 256;
    let mut ctx = Aarch64RegisterContext::default();
    ctx.sp = sp;
    ctx.x[0] = 0x1234;
    ctx.x[1] = 0x5678;
    let ctx = run(&program(&[STP_X0_X1_SP, MOVZ_X0_0, LDP_X0_X1_SP, RET]), ctx);
    assert_eq!(ctx.x[0], 0x1234);
    assert_eq!(ctx.x[1], 0x5678);
}

#[test]
fn csinc_else_increments() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.z = 0;
    let ctx = run(
        &program(&[MOVZ_X0_10, MOVZ_X1_20, CSINC_X2_X0_X1_EQ, RET]),
        ctx,
    );
    assert_eq!(ctx.x[2], 21);
}

#[test]
fn csinc_true_picks_first() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.z = 1;
    let ctx = run(
        &program(&[MOVZ_X0_10, MOVZ_X1_20, CSINC_X2_X0_X1_EQ, RET]),
        ctx,
    );
    assert_eq!(ctx.x[2], 10);
}

#[test]
fn csinv_else_inverts() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.z = 0;
    let ctx = run(
        &program(&[MOVZ_X0_10, MOVZ_X1_20, CSINV_X2_X0_X1_EQ, RET]),
        ctx,
    );
    assert_eq!(ctx.x[2], !20u64);
}

#[test]
fn csneg_else_negates() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.z = 0;
    let ctx = run(
        &program(&[MOVZ_X0_10, MOVZ_X1_20, CSNEG_X2_X0_X1_EQ, RET]),
        ctx,
    );
    assert_eq!(ctx.x[2] as i64, -20);
}

#[test]
fn clz_counts_leading_zeros() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = 1;
    let ctx = run(&program(&[CLZ_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[0], 63);
}

#[test]
fn rbit_reverses_bits() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = 1;
    let ctx = run(&program(&[RBIT_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[0], 0x8000_0000_0000_0000);
}

#[test]
fn rev_reverses_bytes() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = 0x0011_2233_4455_6677;
    let ctx = run(&program(&[REV_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[0], 0x7766_5544_3322_1100);
}

#[test]
fn adr_forms_byte_address() {
    // adr does not page-mask.
    let ctx = run(
        &program(&[ADR_X0_PLUS8, RET]),
        Aarch64RegisterContext::default(),
    );
    assert_eq!(ctx.x[0], BASE + 8);
}

#[test]
fn mvn_inverts() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[1] = 0x00FF;
    let ctx = run(&program(&[MVN_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[0], !0x00FFu64);
}

#[test]
fn bic_and_with_inverted() {
    let mut ctx = Aarch64RegisterContext::default();
    ctx.x[0] = 0xFF;
    ctx.x[1] = 0x0F;
    let ctx = run(&program(&[BIC_X2_X0_X1, RET]), ctx);
    assert_eq!(ctx.x[2], 0xF0);
}

#[test]
fn interpreter_fallback_handles_unsupported_ldr_operand_form() {
    unsafe extern "C" fn interpret(ctx: *mut Aarch64RegisterContext, count: u64) {
        let ctx = unsafe { &mut *ctx };
        ctx.x[0] = ctx.pc;
        ctx.x[1] = count;
        ctx.pc += 4;
    }

    let mut ctx = Aarch64RegisterContext::default();
    ctx.callbacks.interpreter_fallback = interpret;
    let ldr_q0 = 0x3dc0_0000u32.to_le_bytes(); // ldr q0, [x0]
    let config = LifterConfig {
        interpreter_fallback: true,
        ..LifterConfig::default()
    };
    let ctx = run_with_config(&program(&[ldr_q0, RET]), ctx, config);
    assert_eq!((ctx.x[0], ctx.x[1]), (BASE, 1));
    assert_eq!(ctx.exit_reason, ExitReason::Return as u32);
}

#[test]
fn udf_exits_at_the_faulting_instruction() {
    for word in [0u32, 0x1234, 0x3280_0001] {
        // UDF #0, UDF #0x1234, reserved move-wide opcode
        let bytes = program(&[MOVZ_X0_42, word.to_le_bytes(), MOVZ_X0_0, RET]);
        let ctx = run(&bytes, Aarch64RegisterContext::default());
        assert_eq!(ctx.exit_reason, ExitReason::InvalidInstruction as u32);
        assert_eq!((ctx.pc, ctx.x[0]), (BASE + 4, 42));
    }
}

#[test]
fn reserved_scalar_shifts_fault_and_their_boundary_encodings_decode() {
    for (reserved, valid) in [
        (0x52c0_0020u32, 0x52a0_0020u32), // movz w0: lane 32 vs. 16
        (0x12e0_0000, 0x12a0_0000),       // movn w0: lane 48 vs. 16
        (0x72c0_0000, 0xf2c0_0000),       // movk: same lane in W vs. X
        (0x0a02_8020, 0x0a02_7c20),       // and w0, w1, w2: lsl 32 vs. 31
        (0x8b22_5420, 0x8b22_5020),       // add x0, x1, w2: uxtw 5 vs. 4
    ] {
        assert!(decode_region(&valid.to_le_bytes(), BASE)[0].valid);
        let bytes = program(&[MOVZ_X0_42, reserved.to_le_bytes(), RET]);
        let ctx = run(&bytes, Aarch64RegisterContext::default());
        assert_eq!(ctx.exit_reason, ExitReason::InvalidInstruction as u32);
        assert_eq!((ctx.pc, ctx.x[0]), (BASE + 4, 42));
    }
}

#[test]
fn truncated_a64_word_obeys_region_tail_policy() {
    use microlift::arch::aarch64::Aarch64;
    use microlift::core::{exit::TransferKind, lift_to_code};

    let mut bytes = MOVZ_X0_42.to_vec();
    bytes.extend_from_slice(&RET[..2]);
    let config = LifterConfig {
        region_tail_exit: true,
        resume_points: vec![BASE + 4],
        ..LifterConfig::default()
    };
    let code = lift_to_code::<Aarch64>(&bytes, BASE, config.clone()).unwrap();
    assert_eq!(code.resume_points, vec![BASE]);
    let ctx = run_with_config(&bytes, Aarch64RegisterContext::default(), config.clone());
    assert_eq!((ctx.pc, ctx.x[0]), (BASE + 4, 42));
    assert_eq!(ctx.exit_reason, ExitReason::UnknownJump as u32);
    assert_eq!(ctx.exit_code, TransferKind::RegionTail as u32);

    let ctx = run(&bytes, Aarch64RegisterContext::default());
    assert_eq!(
        (ctx.pc, ctx.exit_reason),
        (BASE + 4, ExitReason::InvalidInstruction as u32)
    );
    let ctx = run_with_config(&RET[..2], Aarch64RegisterContext::default(), config);
    assert_eq!(
        (ctx.pc, ctx.exit_reason),
        (BASE, ExitReason::InvalidInstruction as u32)
    );
}

#[test]
fn ret_to_a_local_block_continues_in_the_region() {
    use microlift::core::exit::TransferKind;

    let ret_x1 = 0xd65f_0020u32.to_le_bytes();
    let bytes = program(&[ret_x1, MOVZ_X0_0, MOVZ_X0_42, RET]);
    let mut ctx = Aarch64RegisterContext::default();
    ctx.image_base = 0x8000;
    ctx.x[1] = ctx.image_base + 8;
    ctx.x[30] = 0x9000;
    let config = LifterConfig {
        resume_points: vec![BASE + 8],
        ..LifterConfig::default()
    };
    let ctx = run_with_config(&bytes, ctx, config);
    assert_eq!((ctx.x[0], ctx.pc), (42, 0x9000));
    assert_eq!(ctx.exit_reason, ExitReason::Return as u32);
    assert_eq!(ctx.exit_code, TransferKind::Return as u32);
}

#[test]
fn authenticated_transfers_have_their_architectural_successors() {
    use microlift::arch::aarch64::Aarch64;
    use microlift::cfg::decode_reachable;

    for (word, kind, reached) in [
        (0xd71f_0822u32, ControlFlowKind::IndirectBranch, 1), // braa x1, x2
        (0xd61f_0c3f, ControlFlowKind::IndirectBranch, 1),    // brabz x1
        (
            0xd73f_0c22,
            ControlFlowKind::Call {
                static_target: None,
            },
            2,
        ), // blrab x1, x2
        (
            0xd63f_083f,
            ControlFlowKind::Call {
                static_target: None,
            },
            2,
        ), // blraaz x1
        (0xd65f_0bff, ControlFlowKind::Ret, 1),               // retaa
        (0xd65f_0fff, ControlFlowKind::Ret, 1),               // retab
    ] {
        let bytes = program(&[word.to_le_bytes(), RET]);
        let insts = decode_reachable::<Aarch64>(&bytes, BASE, &[BASE]);
        assert_eq!(control_flow(&insts[0]).kind, kind, "word {word:#x}");
        assert_eq!(insts.len(), reached, "word {word:#x}");
    }
}

#[test]
fn consistent_conditional_branch_follows_both_paths() {
    let bc_eq = 0x5400_0050u32.to_le_bytes(); // bc.eq .+8
    let bytes = program(&[bc_eq, MOVZ_X0_42, RET]);
    let branch = control_flow(&decode_region(&bytes, BASE)[0]);
    assert_eq!(branch.kind, ControlFlowKind::CondBranch);
    assert_eq!(branch.static_targets, vec![BASE + 8]);
    for (z, expected) in [(0, 42), (1, 0)] {
        let mut ctx = Aarch64RegisterContext::default();
        ctx.z = z;
        assert_eq!(run(&bytes, ctx).x[0], expected);
    }
}

#[test]
fn a_short_code_range_cannot_borrow_an_instruction_from_the_gap() {
    let bytes = program(&[MOVZ_X0_42, RET]);
    for len in 1..=4 {
        for region_tail_exit in [false, true] {
            let config = LifterConfig {
                block_ranges: vec![BASE..BASE + len, BASE + 4..BASE + 8],
                region_tail_exit,
                ..LifterConfig::default()
            };
            let ctx = run_with_config(&bytes, Aarch64RegisterContext::default(), config);
            if len == 4 {
                assert_eq!((ctx.exit_reason, ctx.x[0]), (ExitReason::Return as u32, 42));
            } else {
                assert_eq!(ctx.exit_reason, ExitReason::InvalidInstruction as u32);
                assert_eq!((ctx.pc, ctx.x[0]), (BASE, 0));
            }
        }
    }
}

#[test]
fn always_condition_branches_do_not_reach_fallthrough_data() {
    use microlift::arch::aarch64::Aarch64;
    use microlift::cfg::decode_reachable;

    for word in [0x5400_004eu32, 0x5400_004f, 0x5400_005e, 0x5400_005f] {
        // B and BC with AL or NV always skip the embedded word.
        let bytes = program(&[word.to_le_bytes(), [0; 4], RET]);
        let insts = decode_reachable::<Aarch64>(&bytes, BASE, &[BASE]);
        assert_eq!(control_flow(&insts[0]).kind, ControlFlowKind::DirectBranch);
        let ips: Vec<_> = insts.iter().map(|i| i.ip).collect();
        assert_eq!(ips, [BASE, BASE + 8]);

        let ctx = run(&word.to_le_bytes(), Aarch64RegisterContext::default());
        assert_eq!(ctx.pc, BASE + 8);
        assert_eq!(
            ctx.exit_code,
            microlift::core::exit::TransferKind::ConditionalJump as u32
        );
    }
}
