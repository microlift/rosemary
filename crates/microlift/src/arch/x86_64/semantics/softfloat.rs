//! Software x87 80-bit floating point as pure Cranelift IR.
//!
//! Free `emit_*` builders over raw `(mant: i64, se: i32)` pairs (explicit integer bit at 63; `se` = sign at bit 15, biased exponent below).
//! Free so one body serves inline emission and outlined helpers ([`F80Kernel`]), the default.
//! Subnormal results flush to zero, NaN results are the QNaN indefinite, and the transcendentals ([`emit_f80_trig`],
//! [`emit_f80_yl2x`], [`emit_f80_2xm1`]) are faithful but not correctly rounded.

use cranelift::prelude::*;
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::FunctionBuilder;

const EXP_MAX: i64 = 0x7FFF;
const BIAS: i64 = 16383;
const INT_BIT: i64 = 0x8000_0000_0000_0000u64 as i64;
const FRAC_MASK: i64 = 0x7FFF_FFFF_FFFF_FFFF;
/// x87 QNaN floating-point indefinite: sign 1, exp all-ones, mantissa `1.1000`.
const QNAN_MANT: i64 = 0xC000_0000_0000_0000u64 as i64;
const QNAN_SE: i64 = 0xFFFF;

fn sign_of(b: &mut FunctionBuilder, se: Value) -> Value {
    let s = b.ins().ushr_imm_u(se, 15);
    b.ins().band_imm_u(s, 1)
}

fn exp_of(b: &mut FunctionBuilder, se: Value) -> Value {
    b.ins().band_imm_u(se, EXP_MAX)
}

fn frac_of(b: &mut FunctionBuilder, mant: Value) -> Value {
    b.ins().band_imm_u(mant, FRAC_MASK)
}

fn is_exp_max(b: &mut FunctionBuilder, se: Value) -> Value {
    let e = exp_of(b, se);
    b.ins().icmp_imm_s(IntCC::Equal, e, EXP_MAX)
}

fn is_nan(b: &mut FunctionBuilder, mant: Value, se: Value) -> Value {
    let em = is_exp_max(b, se);
    let f = frac_of(b, mant);
    let fnz = b.ins().icmp_imm_s(IntCC::NotEqual, f, 0);
    b.ins().band(em, fnz)
}

fn is_inf(b: &mut FunctionBuilder, mant: Value, se: Value) -> Value {
    let em = is_exp_max(b, se);
    let f = frac_of(b, mant);
    let fz = b.ins().icmp_imm_s(IntCC::Equal, f, 0);
    b.ins().band(em, fz)
}

fn is_zero(b: &mut FunctionBuilder, mant: Value, se: Value) -> Value {
    let e = exp_of(b, se);
    let ez = b.ins().icmp_imm_s(IntCC::Equal, e, 0);
    let mz = b.ins().icmp_imm_s(IntCC::Equal, mant, 0);
    b.ins().band(ez, mz)
}

fn compose_se(b: &mut FunctionBuilder, sign: Value, exp: Value) -> Value {
    let s = b.ins().ishl_imm_u(sign, 15);
    b.ins().bor(s, exp)
}

fn qnan(b: &mut FunctionBuilder) -> (Value, Value) {
    let m = b.ins().iconst(types::I64, QNAN_MANT);
    let se = b.ins().iconst(types::I32, QNAN_SE);
    (m, se)
}

fn inf(b: &mut FunctionBuilder, sign: Value) -> (Value, Value) {
    let m = b.ins().iconst(types::I64, INT_BIT);
    let e = b.ins().iconst(types::I32, EXP_MAX);
    let se = compose_se(b, sign, e);
    (m, se)
}

fn signed_zero(b: &mut FunctionBuilder, sign: Value) -> (Value, Value) {
    let m = b.ins().iconst(types::I64, 0);
    let e = b.ins().iconst(types::I32, 0);
    let se = compose_se(b, sign, e);
    (m, se)
}

/// Round `sig` up by `inc` (0/1); on overflow to `2^64` reset to the integer bit and report a `+1` exponent step.
/// Returns `(sig_rounded, exp_carry_i32)`.
fn round_significand(b: &mut FunctionBuilder, sig: Value, inc: Value) -> (Value, Value) {
    let sig_r = b.ins().iadd(sig, inc);
    let carry = b.ins().icmp_imm_s(IntCC::Equal, sig_r, 0);
    let msb = b.ins().iconst(types::I64, INT_BIT);
    let sig_final = b.ins().select(carry, msb, sig_r);
    let exp_carry = b.ins().uextend(types::I32, carry);
    (sig_final, exp_carry)
}

/// Select the special-case result for `a op b` from the normal-path `(nm, nse)` and operand classes; `mode` picks multiply vs divide combinations.
#[allow(clippy::too_many_arguments)]
fn apply_specials_mul(
    b: &mut FunctionBuilder,
    nm: Value,
    nse: Value,
    sign: Value,
    a_nan: Value,
    b_nan: Value,
    a_inf: Value,
    b_inf: Value,
    a_zero: Value,
    b_zero: Value,
) -> (Value, Value) {
    let (zm, zse) = signed_zero(b, sign);
    let (im, ise) = inf(b, sign);
    let (qm, qse) = qnan(b);

    let any_zero = b.ins().bor(a_zero, b_zero);
    let any_inf = b.ins().bor(a_inf, b_inf);
    let inf_x_zero = {
        let az_bi = b.ins().band(a_zero, b_inf);
        let ai_bz = b.ins().band(a_inf, b_zero);
        b.ins().bor(az_bi, ai_bz)
    };
    let any_nan = b.ins().bor(a_nan, b_nan);

    let mut m = nm;
    let mut se = nse;
    (m, se) = (
        b.ins().select(any_zero, zm, m),
        b.ins().select(any_zero, zse, se),
    );
    (m, se) = (
        b.ins().select(any_inf, im, m),
        b.ins().select(any_inf, ise, se),
    );
    (m, se) = (
        b.ins().select(inf_x_zero, qm, m),
        b.ins().select(inf_x_zero, qse, se),
    );
    (m, se) = (
        b.ins().select(any_nan, qm, m),
        b.ins().select(any_nan, qse, se),
    );
    (m, se)
}

/// Clamp a normal-path result to Inf on overflow / signed-zero on underflow.
fn clamp_over_under(
    b: &mut FunctionBuilder,
    sign: Value,
    exp: Value,
    nm: Value,
    nse: Value,
) -> (Value, Value) {
    let overflow = b
        .ins()
        .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, exp, EXP_MAX);
    let underflow = b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, exp, 0);
    let (im, ise) = inf(b, sign);
    let (zm, zse) = signed_zero(b, sign);
    let m = b.ins().select(overflow, im, nm);
    let se = b.ins().select(overflow, ise, nse);
    let m = b.ins().select(underflow, zm, m);
    let se = b.ins().select(underflow, zse, se);
    (m, se)
}

pub fn emit_f80_mul(
    b: &mut FunctionBuilder,
    am: Value,
    ase: Value,
    bm: Value,
    bse: Value,
) -> (Value, Value) {
    let sign_a = sign_of(b, ase);
    let sign_b = sign_of(b, bse);
    let sign = b.ins().bxor(sign_a, sign_b);
    let exp_a = exp_of(b, ase);
    let exp_b = exp_of(b, bse);

    let a_nan = is_nan(b, am, ase);
    let b_nan = is_nan(b, bm, bse);
    let a_inf = is_inf(b, am, ase);
    let b_inf = is_inf(b, bm, bse);
    let a_zero = is_zero(b, am, ase);
    let b_zero = is_zero(b, bm, bse);

    // 128-bit product of significands in [2^63, 2^64): MSB at bit 126 or 127.
    let pa = b.ins().uextend(types::I128, am);
    let pb = b.ins().uextend(types::I128, bm);
    let prod = b.ins().imul(pa, pb);

    // top = 1 when the product reached bit 127.
    let top128 = b.ins().ushr_imm_u(prod, 127);
    let top = b.ins().ireduce(types::I32, top128);

    // shift = 63 + top lands the integer bit at bit 63.
    let top128_ext = b.ins().uextend(types::I128, top);
    let extract_shift = b.ins().iadd_imm_s(top128_ext, 63);
    let sig128 = b.ins().ushr(prod, extract_shift);
    let sig = b.ins().ireduce(types::I64, sig128);

    let one64 = b.ins().iconst(types::I64, 1);
    let one128 = b.ins().uextend(types::I128, one64);
    let mask = {
        let sh = b.ins().ishl(one128, extract_shift);
        b.ins().iadd_imm_s(sh, -1)
    };
    let rem = b.ins().band(prod, mask);
    let half = {
        let hs = b.ins().iadd_imm_s(extract_shift, -1);
        b.ins().ishl(one128, hs)
    };
    let gt = b.ins().icmp(IntCC::UnsignedGreaterThan, rem, half);
    let eq = b.ins().icmp(IntCC::Equal, rem, half);
    let odd = {
        let o = b.ins().band_imm_u(sig, 1);
        b.ins().icmp_imm_s(IntCC::NotEqual, o, 0)
    };
    let tie = b.ins().band(eq, odd);
    let round_up = b.ins().bor(gt, tie);
    let inc = b.ins().uextend(types::I64, round_up);
    let (sig_r, exp_carry) = round_significand(b, sig, inc);

    // Biased result exponent: ea + eb - bias + top + carry.
    let esum = b.ins().iadd(exp_a, exp_b);
    let esum = b.ins().iadd_imm_s(esum, -BIAS);
    let esum = b.ins().iadd(esum, top);
    let exp = b.ins().iadd(esum, exp_carry);

    let nse = compose_se(b, sign, exp);
    let (nm, nse) = clamp_over_under(b, sign, exp, sig_r, nse);
    apply_specials_mul(b, nm, nse, sign, a_nan, b_nan, a_inf, b_inf, a_zero, b_zero)
}

/// Unsigned 128-bit division by restoring shift/subtract, returning `(quotient, remainder)`; the backend has no `udiv.i128`.
fn udivmod128(b: &mut FunctionBuilder, n: Value, d: Value) -> (Value, Value) {
    let i128 = types::I128;
    let zero = {
        let z = b.ins().iconst(types::I64, 0);
        b.ins().uextend(i128, z)
    };
    let one = {
        let o = b.ins().iconst(types::I64, 1);
        b.ins().uextend(i128, o)
    };

    let loop_b = b.create_block();
    b.append_block_param(loop_b, types::I64);
    b.append_block_param(loop_b, i128);
    b.append_block_param(loop_b, i128);
    let body = b.create_block();
    b.append_block_param(body, types::I64);
    b.append_block_param(body, i128);
    b.append_block_param(body, i128);
    let exit = b.create_block();
    b.append_block_param(exit, i128);
    b.append_block_param(exit, i128);

    let k0 = b.ins().iconst(types::I64, 0);
    b.ins().jump(loop_b, &[k0.into(), zero.into(), zero.into()]);

    b.switch_to_block(loop_b);
    let k = b.block_params(loop_b)[0];
    let q = b.block_params(loop_b)[1];
    let r = b.block_params(loop_b)[2];
    let done = b.ins().icmp_imm_s(IntCC::Equal, k, 128);
    b.ins().brif(
        done,
        exit,
        &[q.into(), r.into()],
        body,
        &[k.into(), q.into(), r.into()],
    );

    b.switch_to_block(body);
    let k = b.block_params(body)[0];
    let q = b.block_params(body)[1];
    let r = b.block_params(body)[2];
    let c127 = b.ins().iconst(types::I64, 127);
    let bit_pos = b.ins().isub(c127, k);
    let r_sh = b.ins().ishl_imm_u(r, 1);
    let n_bit = {
        let nb = b.ins().ushr(n, bit_pos);
        b.ins().band(nb, one)
    };
    let r_new = b.ins().bor(r_sh, n_bit);
    let ge = b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, r_new, d);
    let r_sub = b.ins().isub(r_new, d);
    let r_out = b.ins().select(ge, r_sub, r_new);
    let q_bit = b.ins().ishl(one, bit_pos);
    let q_set = b.ins().bor(q, q_bit);
    let q_out = b.ins().select(ge, q_set, q);
    let k_next = b.ins().iadd_imm_s(k, 1);
    b.ins()
        .jump(loop_b, &[k_next.into(), q_out.into(), r_out.into()]);

    b.switch_to_block(exit);
    let quot = b.block_params(exit)[0];
    let rem = b.block_params(exit)[1];
    b.seal_block(loop_b);
    b.seal_block(body);
    b.seal_block(exit);
    (quot, rem)
}

pub fn emit_f80_div(
    b: &mut FunctionBuilder,
    am: Value,
    ase: Value,
    bm: Value,
    bse: Value,
) -> (Value, Value) {
    let sign_a = sign_of(b, ase);
    let sign_b = sign_of(b, bse);
    let sign = b.ins().bxor(sign_a, sign_b);
    let exp_a = exp_of(b, ase);
    let exp_b = exp_of(b, bse);

    let a_nan = is_nan(b, am, ase);
    let b_nan = is_nan(b, bm, bse);
    let a_inf = is_inf(b, am, ase);
    let b_inf = is_inf(b, bm, bse);
    let a_zero = is_zero(b, am, ase);
    let b_zero = is_zero(b, bm, bse);

    // Q = floor(am * 2^64 / bm), R = remainder.  am,bm in [2^63,2^64) ->
    // Q in (2^63, 2^65).
    let num = {
        let a128 = b.ins().uextend(types::I128, am);
        b.ins().ishl_imm_u(a128, 64)
    };
    let den = b.ins().uextend(types::I128, bm);
    let (q, r) = udivmod128(b, num, den);

    let q_small = b.ins().ireduce(types::I64, q);
    let q_big_128 = b.ins().ushr_imm_u(q, 1);
    let q_big = b.ins().ireduce(types::I64, q_big_128);
    // is_big when Q >= 2^64 (bit 64 or higher set).
    let is_big = {
        let hi = b.ins().ushr_imm_u(q, 64);
        let hi = b.ins().ireduce(types::I64, hi);
        b.ins().icmp_imm_s(IntCC::NotEqual, hi, 0)
    };
    let sig = b.ins().select(is_big, q_big, q_small);

    // Rounding. big: guard = Q&1, sticky = (R != 0); small: compare 2R with bm.
    let r_nz = {
        let z128 = {
            let z = b.ins().iconst(types::I64, 0);
            b.ins().uextend(types::I128, z)
        };
        b.ins().icmp(IntCC::NotEqual, r, z128)
    };
    let guard_big = b.ins().band_imm_u(q_small, 1);
    let guard_big = b.ins().icmp_imm_s(IntCC::NotEqual, guard_big, 0);
    let sig_odd = {
        let o = b.ins().band_imm_u(sig, 1);
        b.ins().icmp_imm_s(IntCC::NotEqual, o, 0)
    };
    let round_big = {
        let sticky_or_odd = b.ins().bor(r_nz, sig_odd);
        b.ins().band(guard_big, sticky_or_odd)
    };
    let round_small = {
        let two_r = b.ins().ishl_imm_u(r, 1);
        let gt = b.ins().icmp(IntCC::UnsignedGreaterThan, two_r, den);
        let eq = b.ins().icmp(IntCC::Equal, two_r, den);
        let tie = b.ins().band(eq, sig_odd);
        b.ins().bor(gt, tie)
    };
    let round_up = b.ins().select(is_big, round_big, round_small);
    let inc = b.ins().uextend(types::I64, round_up);
    let (sig_r, exp_carry) = round_significand(b, sig, inc);

    // Biased result exponent: ea - eb + (bias - 1) + is_big + carry.
    let ediff = b.ins().isub(exp_a, exp_b);
    let ediff = b.ins().iadd_imm_s(ediff, BIAS - 1);
    let big_adj = b.ins().uextend(types::I32, is_big);
    let ediff = b.ins().iadd(ediff, big_adj);
    let exp = b.ins().iadd(ediff, exp_carry);

    let nse = compose_se(b, sign, exp);
    let (nm, nse) = clamp_over_under(b, sign, exp, sig_r, nse);

    let (zm, zse) = signed_zero(b, sign);
    let (im, ise) = inf(b, sign);
    let (qm, qse) = qnan(b);
    let mut m = nm;
    let mut se = nse;
    // finite / inf = 0
    (m, se) = (b.ins().select(b_inf, zm, m), b.ins().select(b_inf, zse, se));
    // 0 / finite = 0
    (m, se) = (
        b.ins().select(a_zero, zm, m),
        b.ins().select(a_zero, zse, se),
    );
    // finite / 0 = inf
    (m, se) = (
        b.ins().select(b_zero, im, m),
        b.ins().select(b_zero, ise, se),
    );
    // inf / finite = inf
    (m, se) = (b.ins().select(a_inf, im, m), b.ins().select(a_inf, ise, se));
    // inf / inf = NaN
    let inf_inf = b.ins().band(a_inf, b_inf);
    (m, se) = (
        b.ins().select(inf_inf, qm, m),
        b.ins().select(inf_inf, qse, se),
    );
    // 0 / 0 = NaN
    let zero_zero = b.ins().band(a_zero, b_zero);
    (m, se) = (
        b.ins().select(zero_zero, qm, m),
        b.ins().select(zero_zero, qse, se),
    );
    // NaN operand
    let any_nan = b.ins().bor(a_nan, b_nan);
    (m, se) = (
        b.ins().select(any_nan, qm, m),
        b.ins().select(any_nan, qse, se),
    );
    (m, se)
}


/// Count leading zeros of a 128-bit value, returned as an `I64`.
fn clz128(b: &mut FunctionBuilder, x: Value) -> Value {
    let hi = {
        let h = b.ins().ushr_imm_u(x, 64);
        b.ins().ireduce(types::I64, h)
    };
    let lo = b.ins().ireduce(types::I64, x);
    let hi_nz = b.ins().icmp_imm_s(IntCC::NotEqual, hi, 0);
    let clz_hi = b.ins().clz(hi);
    let clz_lo = {
        let c = b.ins().clz(lo);
        b.ins().iadd_imm_s(c, 64)
    };
    b.ins().select(hi_nz, clz_hi, clz_lo)
}

pub fn emit_f80_add(
    b: &mut FunctionBuilder,
    am: Value,
    ase: Value,
    bm: Value,
    bse: Value,
) -> (Value, Value) {
    let sign_a = sign_of(b, ase);
    let sign_b = sign_of(b, bse);
    let exp_a = exp_of(b, ase);
    let exp_b = exp_of(b, bse);

    let a_nan = is_nan(b, am, ase);
    let b_nan = is_nan(b, bm, bse);
    let a_inf = is_inf(b, am, ase);
    let b_inf = is_inf(b, bm, bse);

    // Order by exponent: `hi` gets the larger-or-equal exponent.
    let a_ge = b.ins().icmp(IntCC::SignedGreaterThanOrEqual, exp_a, exp_b);
    let hi_m = b.ins().select(a_ge, am, bm);
    let lo_m = b.ins().select(a_ge, bm, am);
    let hi_sign = b.ins().select(a_ge, sign_a, sign_b);
    let lo_sign = b.ins().select(a_ge, sign_b, sign_a);
    let exp_hi = b.ins().select(a_ge, exp_a, exp_b);
    let exp_lo = b.ins().select(a_ge, exp_b, exp_a);
    let d = b.ins().isub(exp_hi, exp_lo); // >= 0

    // Mantissas in the high 64 bits of a 128-bit word (64 guard bits below).
    let hi128 = {
        let h = b.ins().uextend(types::I128, hi_m);
        b.ins().ishl_imm_u(h, 64)
    };
    let lo128 = {
        let l = b.ins().uextend(types::I128, lo_m);
        b.ins().ishl_imm_u(l, 64)
    };

    let one64 = b.ins().iconst(types::I64, 1);
    let one128 = b.ins().uextend(types::I128, one64);
    let bit127 = b.ins().ishl_imm_u(one128, 127);
    let mask64 = {
        let s = b.ins().ishl_imm_u(one128, 64);
        b.ins().iadd_imm_s(s, -1)
    };

    // Align `lo` right by `d` (capped at 127), accumulating a sticky bit.
    let big_shift = b.ins().icmp_imm_s(IntCC::SignedGreaterThan, d, 127);
    let d_cap = {
        let c127 = b.ins().iconst(types::I32, 127);
        b.ins().select(big_shift, c127, d)
    };
    let d_cap128 = b.ins().uextend(types::I128, d_cap);
    let lo_shifted = b.ins().ushr(lo128, d_cap128);
    let lost_mask = {
        let s = b.ins().ishl(one128, d_cap128);
        b.ins().iadd_imm_s(s, -1)
    };
    let lost = b.ins().band(lo128, lost_mask);
    let lost_nz = b.ins().icmp_imm_s(IntCC::NotEqual, lost, 0);
    let lo_all_nz = b.ins().icmp_imm_s(IntCC::NotEqual, lo128, 0);
    let sticky = b.ins().select(big_shift, lo_all_nz, lost_nz);
    let zero128 = {
        let z = b.ins().iconst(types::I64, 0);
        b.ins().uextend(types::I128, z)
    };
    let lo_aligned = b.ins().select(big_shift, zero128, lo_shifted);
    let sticky128 = b.ins().uextend(types::I128, sticky);
    let lo_aligned = b.ins().bor(lo_aligned, sticky128);

    let same_sign = b.ins().icmp(IntCC::Equal, sign_a, sign_b);

    let sum = b.ins().iadd(hi128, lo_aligned);
    let carry = b.ins().icmp(IntCC::UnsignedLessThan, sum, hi128);
    let sum_shr1 = b.ins().ushr_imm_u(sum, 1);
    let sum_lost = b.ins().band(sum, one128);
    let sum_carry = {
        let s = b.ins().bor(sum_shr1, bit127);
        b.ins().bor(s, sum_lost)
    };
    let add_res = b.ins().select(carry, sum_carry, sum);
    let add_exp = {
        let c = b.ins().uextend(types::I32, carry);
        b.ins().iadd(exp_hi, c)
    };

    // Effective subtraction: select the non-negative difference directly; `select(uge(a,b), a, b)` folds to `umax.i128`, which x86 cannot lower.
    let hi_ge = b
        .ins()
        .icmp(IntCC::UnsignedGreaterThanOrEqual, hi128, lo_aligned);
    let d_hilo = b.ins().isub(hi128, lo_aligned);
    let d_lohi = b.ins().isub(lo_aligned, hi128);
    let diff = b.ins().select(hi_ge, d_hilo, d_lohi);
    let sub_sign = b.ins().select(hi_ge, hi_sign, lo_sign);
    let diff_zero = b.ins().icmp(IntCC::Equal, diff, zero128);
    let cz = clz128(b, diff);
    let cz128 = b.ins().uextend(types::I128, cz);
    let sub_res = b.ins().ishl(diff, cz128);
    let sub_exp = {
        let cz32 = b.ins().ireduce(types::I32, cz);
        b.ins().isub(exp_hi, cz32)
    };

    let res128 = b.ins().select(same_sign, add_res, sub_res);
    let res_exp = b.ins().select(same_sign, add_exp, sub_exp);
    let res_sign = b.ins().select(same_sign, hi_sign, sub_sign);

    let keep = {
        let k = b.ins().ushr_imm_u(res128, 64);
        b.ins().ireduce(types::I64, k)
    };
    let round_bits = {
        let r = b.ins().band(res128, mask64);
        b.ins().ireduce(types::I64, r)
    };
    let half = b.ins().iconst(types::I64, INT_BIT);
    let gt = b.ins().icmp(IntCC::UnsignedGreaterThan, round_bits, half);
    let eq = b.ins().icmp(IntCC::Equal, round_bits, half);
    let odd = {
        let o = b.ins().band_imm_u(keep, 1);
        b.ins().icmp_imm_s(IntCC::NotEqual, o, 0)
    };
    let tie = b.ins().band(eq, odd);
    let round_up = b.ins().bor(gt, tie);
    let inc = b.ins().uextend(types::I64, round_up);
    let (sig_r, exp_carry) = round_significand(b, keep, inc);
    let final_exp = b.ins().iadd(res_exp, exp_carry);

    let nse = compose_se(b, res_sign, final_exp);
    let (nm, nse) = clamp_over_under(b, res_sign, final_exp, sig_r, nse);

    // Exact cancellation (effective subtraction to zero) -> +0.
    let not_same = b.ins().bxor_imm_u(same_sign, 1);
    let cancel = b.ins().band(not_same, diff_zero);
    let zero_m = b.ins().iconst(types::I64, 0);
    let zero_se = b.ins().iconst(types::I32, 0);
    let nm = b.ins().select(cancel, zero_m, nm);
    let nse = b.ins().select(cancel, zero_se, nse);

    // Infinities and NaNs; a zero operand has mantissa 0 and aligns to nothing, so zeros take the normal path.
    let both_inf = b.ins().band(a_inf, b_inf);
    let signs_differ = b.ins().icmp(IntCC::NotEqual, sign_a, sign_b);
    let inf_nan = b.ins().band(both_inf, signs_differ);
    let any_inf = b.ins().bor(a_inf, b_inf);
    let inf_sign = b.ins().select(a_inf, sign_a, sign_b);
    let (im, ise) = inf(b, inf_sign);
    let (qm, qse) = qnan(b);
    let any_nan = b.ins().bor(a_nan, b_nan);

    let m = b.ins().select(any_inf, im, nm);
    let se = b.ins().select(any_inf, ise, nse);
    let m = b.ins().select(inf_nan, qm, m);
    let se = b.ins().select(inf_nan, qse, se);
    let m = b.ins().select(any_nan, qm, m);
    let se = b.ins().select(any_nan, qse, se);
    (m, se)
}

/// Emit `a - b` (implemented as `a + (-b)`).
pub fn emit_f80_sub(
    b: &mut FunctionBuilder,
    am: Value,
    ase: Value,
    bm: Value,
    bse: Value,
) -> (Value, Value) {
    let neg_bse = b.ins().bxor_imm_u(bse, 0x8000);
    emit_f80_add(b, am, ase, bm, neg_bse)
}

/// Integer square root of a 128-bit value as `(floor_sqrt, remainder)` (`remainder = n - floor_sqrt^2`); bit-by-bit restoring.
fn isqrt128(b: &mut FunctionBuilder, n0: Value) -> (Value, Value) {
    let i128 = types::I128;
    let zero = {
        let z = b.ins().iconst(types::I64, 0);
        b.ins().uextend(i128, z)
    };
    let one = {
        let o = b.ins().iconst(types::I64, 1);
        b.ins().uextend(i128, o)
    };
    let bit0 = b.ins().ishl_imm_u(one, 126); // 4^63, the largest power of four < 2^128

    let loop_b = b.create_block();
    b.append_block_param(loop_b, i128); // n
    b.append_block_param(loop_b, i128); // res
    b.append_block_param(loop_b, i128); // bit
    let body = b.create_block();
    b.append_block_param(body, i128);
    b.append_block_param(body, i128);
    b.append_block_param(body, i128);
    let exit = b.create_block();
    b.append_block_param(exit, i128); // remainder (n)
    b.append_block_param(exit, i128); // res

    b.ins().jump(loop_b, &[n0.into(), zero.into(), bit0.into()]);

    b.switch_to_block(loop_b);
    let n = b.block_params(loop_b)[0];
    let res = b.block_params(loop_b)[1];
    let bit = b.block_params(loop_b)[2];
    let cont = b.ins().icmp(IntCC::NotEqual, bit, zero);
    b.ins().brif(
        cont,
        body,
        &[n.into(), res.into(), bit.into()],
        exit,
        &[n.into(), res.into()],
    );

    b.switch_to_block(body);
    let n = b.block_params(body)[0];
    let res = b.block_params(body)[1];
    let bit = b.block_params(body)[2];
    let res_plus_bit = b.ins().iadd(res, bit);
    let ge = b
        .ins()
        .icmp(IntCC::UnsignedGreaterThanOrEqual, n, res_plus_bit);
    let n_sub = b.ins().isub(n, res_plus_bit);
    let n_new = b.ins().select(ge, n_sub, n);
    let res_shr = b.ins().ushr_imm_u(res, 1);
    let res_add = b.ins().iadd(res_shr, bit);
    let res_new = b.ins().select(ge, res_add, res_shr);
    let bit_new = b.ins().ushr_imm_u(bit, 2);
    b.ins()
        .jump(loop_b, &[n_new.into(), res_new.into(), bit_new.into()]);

    b.switch_to_block(exit);
    let rem = b.block_params(exit)[0];
    let sqrt = b.block_params(exit)[1];
    b.seal_block(loop_b);
    b.seal_block(body);
    b.seal_block(exit);
    (sqrt, rem)
}

pub fn emit_f80_sqrt(b: &mut FunctionBuilder, am: Value, ase: Value) -> (Value, Value) {
    let sign = sign_of(b, ase);
    let ebiased = exp_of(b, ase);
    let a_nan = is_nan(b, am, ase);
    let a_inf = is_inf(b, am, ase);
    let a_zero = is_zero(b, am, ase);
    let is_neg = b.ins().icmp_imm_s(IntCC::Equal, sign, 1);

    // Radicand scaled so the effective exponent is even: shift 64 for even biased exponent, 63 for odd.
    let even = {
        let lsb = b.ins().band_imm_u(ebiased, 1);
        b.ins().icmp_imm_s(IntCC::Equal, lsb, 0)
    };
    let k = {
        let k64 = b.ins().iconst(types::I32, 64);
        let k63 = b.ins().iconst(types::I32, 63);
        b.ins().select(even, k64, k63)
    };
    let k128 = b.ins().uextend(types::I128, k);
    let rad = {
        let a128 = b.ins().uextend(types::I128, am);
        b.ins().ishl(a128, k128)
    };
    let (q128, rem) = isqrt128(b, rad);
    let q = b.ins().ireduce(types::I64, q128);

    // sqrt is never exactly halfway: round up iff the remainder exceeds the truncated root.
    let round_up = b.ins().icmp(IntCC::UnsignedGreaterThan, rem, q128);
    let inc = b.ins().uextend(types::I64, round_up);
    let (sig_r, exp_carry) = round_significand(b, q, inc);

    // Biased exponent: (ebiased - 16384)/2 + 16383 (even) or (ebiased - 16383)/2 + 16383 (odd).
    let base = {
        let be = b.ins().iadd_imm_s(ebiased, -16384);
        let bo = b.ins().iadd_imm_s(ebiased, -16383);
        b.ins().select(even, be, bo)
    };
    let er = {
        let h = b.ins().sshr_imm_u(base, 1);
        b.ins().iadd_imm_s(h, 16383)
    };
    let exp = b.ins().iadd(er, exp_carry);

    let nse = compose_se(b, sign, exp);
    let (nm, nse) = clamp_over_under(b, sign, exp, sig_r, nse);

    let (qm, qse) = qnan(b);
    let (zm, zse) = signed_zero(b, sign);
    let pos = b.ins().iconst(types::I32, 0);
    let (im, ise) = inf(b, pos); // +inf
    let neg_nonzero = {
        let nz = b.ins().bxor_imm_u(a_zero, 1);
        b.ins().band(is_neg, nz)
    };

    let m = b.ins().select(a_zero, zm, nm);
    let se = b.ins().select(a_zero, zse, nse);
    let m = b.ins().select(a_inf, im, m);
    let se = b.ins().select(a_inf, ise, se);
    let m = b.ins().select(neg_nonzero, qm, m);
    let se = b.ins().select(neg_nonzero, qse, se);
    let m = b.ins().select(a_nan, qm, m);
    let se = b.ins().select(a_nan, qse, se);
    (m, se)
}

/// Ordered compare of two raw 80-bit values, returning `(unordered, equal, less_than)` as I8;
/// when unordered the other two are unspecified (callers OR `unordered` into the flags).
pub fn emit_f80_cmp(
    b: &mut FunctionBuilder,
    am: Value,
    ase: Value,
    bm: Value,
    bse: Value,
) -> (Value, Value, Value) {
    let a_nan = is_nan(b, am, ase);
    let b_nan = is_nan(b, bm, bse);
    let unord = b.ins().bor(a_nan, b_nan);

    let a_zero = is_zero(b, am, ase);
    let b_zero = is_zero(b, bm, bse);
    let sa = sign_of(b, ase);
    let sb = sign_of(b, bse);
    // Treat both signed zeros as +0 so -0 == +0.
    let zero_i32 = b.ins().iconst(types::I32, 0);
    let sa_eff = b.ins().select(a_zero, zero_i32, sa);
    let sb_eff = b.ins().select(b_zero, zero_i32, sb);

    // Magnitude key: (exp << 64) | mant; zeros are 0.
    let exp_a = exp_of(b, ase);
    let exp_b = exp_of(b, bse);
    let mag = |b: &mut FunctionBuilder, exp: Value, mant: Value| -> Value {
        let e128 = b.ins().uextend(types::I128, exp);
        let e_hi = b.ins().ishl_imm_u(e128, 64);
        let m128 = b.ins().uextend(types::I128, mant);
        b.ins().bor(e_hi, m128)
    };
    let mag_a = mag(b, exp_a, am);
    let mag_b = mag(b, exp_b, bm);

    let signs_diff = b.ins().icmp(IntCC::NotEqual, sa_eff, sb_eff);
    let mag_lt = b.ins().icmp(IntCC::UnsignedLessThan, mag_a, mag_b);
    let mag_gt = b.ins().icmp(IntCC::UnsignedGreaterThan, mag_a, mag_b);
    let mag_eq = b.ins().icmp(IntCC::Equal, mag_a, mag_b);

    let a_is_neg = b.ins().icmp_imm_s(IntCC::Equal, sa_eff, 1);
    // Same sign: positive -> lt by magnitude; negative -> lt by reversed magnitude.
    let same_sign_lt = b.ins().select(a_is_neg, mag_gt, mag_lt);
    // Different signs: a < b iff a is the negative one.
    let lt = b.ins().select(signs_diff, a_is_neg, same_sign_lt);
    let not_signs_diff = b.ins().bxor_imm_u(signs_diff, 1);
    let eq = b.ins().band(not_signs_diff, mag_eq);

    (unord, eq, lt)
}

/// `floor((2/pi) * 2^256)`, least-significant limb first.
/// Payne-Hanek needs `2/pi` far past 80 bits; 256 covers `|x| < 2^63` (worst-case cancellation ~2^-70).
const TWO_OVER_PI_Q256: [u64; 4] = [
    0xFE51_63AB_DEBB_C561,
    0xDB62_9599_3C43_9041,
    0xFC27_57D1_F534_DDC0,
    0xA2F9_836E_4E44_1529,
];

/// `floor((pi/2) * 2^127)`, as `(high, low)` 64-bit halves.
const PI_OVER_2_Q127: (u64, u64) = (0xC90F_DAA2_2168_C234, 0xC4C6_628B_80DC_1CD1);

/// Taylor coefficients of `cos` in `u = r^2`: `(-1)^k / (2k)!`, Q126 `(high, low)`; twelve terms give error below 2^-87 over `|r| <= pi/4`.
const COS_COEFFS_Q126: [(u64, u64); TRIG_POLY_TERMS] = [
    (0x4000_0000_0000_0000, 0x0000_0000_0000_0000),
    (0xE000_0000_0000_0000, 0x0000_0000_0000_0000),
    (0x02AA_AAAA_AAAA_AAAA, 0xAAAA_AAAA_AAAA_AAAB),
    (0xFFE9_3E93_E93E_93E9, 0x3E93_E93E_93E9_3E94),
    (0x0000_6806_8068_0680, 0x6806_8068_0680_6807),
    (0xFFFF_FED8_1B04_8876, 0x0A38_D10F_E92C_159A),
    (0x0000_0002_3DDB_1DFF, 0x1B12_F6A8_9B53_0F5A),
    (0xFFFF_FFFF_FCD8_D16A, 0xE7F0_6C5B_E8A4_1D74),
    (0x0000_0000_0003_5CFE, 0x7CE6_7703_E23B_0CAD),
    (0xFFFF_FFFF_FFFF_FD2F, 0xB0F3_88D0_4D10_89FF),
    (0x0000_0000_0000_0001, 0xE542_BA40_2022_507B),
    (0xFFFF_FFFF_FFFF_FFFF, 0xFEF3_1C69_2480_7AD7),
];

/// Taylor coefficients of `sin(r)/r` in `u = r^2`: `(-1)^k / (2k+1)!`, Q126.
const SIN_COEFFS_Q126: [(u64, u64); TRIG_POLY_TERMS] = [
    (0x4000_0000_0000_0000, 0x0000_0000_0000_0000),
    (0xF555_5555_5555_5555, 0x5555_5555_5555_5555),
    (0x0088_8888_8888_8888, 0x8888_8888_8888_8889),
    (0xFFFC_BFCB_FCBF_CBFC, 0xBFCB_FCBF_CBFC_BFCC),
    (0x0000_0B8E_F1D2_AB63, 0x99C7_D560_E447_2801),
    (0xFFFF_FFE5_19BA_980A, 0xBB1C_7018_B81B_47C8),
    (0x0000_0000_2C24_8C27, 0x50DA_12F9_4706_63A4),
    (0xFFFF_FFFF_FFCA_3018, 0x3198_8FC1_DC4F_352A),
    (0x0000_0000_0000_32A5, 0x8EE0_615A_94D6_4C0A),
    (0xFFFF_FFFF_FFFF_FFDA, 0x16C9_72FD_7D51_B66C),
    (0x0000_0000_0000_0000, 0x171B_8EF6_DCF5_718C),
    (0xFFFF_FFFF_FFFF_FFFF, 0xFFF4_4F25_F674_E3F3),
];

const TRIG_POLY_TERMS: usize = 12;

/// Biased exponent of `0.5`: at or above it an argument may exceed `pi/4` and needs reducing.
const REDUCE_MIN_EXP: i64 = 16382;

/// Materialise a 128-bit constant from 64-bit halves (`iconst` tops out at `I64`).
fn const_i128(b: &mut FunctionBuilder, hi: u64, lo: u64) -> Value {
    let h = b.ins().iconst(types::I64, hi as i64);
    let l = b.ins().iconst(types::I64, lo as i64);
    join128(b, h, l)
}

fn join128(b: &mut FunctionBuilder, hi: Value, lo: Value) -> Value {
    let h = b.ins().uextend(types::I128, hi);
    let h = b.ins().ishl_imm_u(h, 64);
    let l = b.ins().uextend(types::I128, lo);
    b.ins().bor(h, l)
}

fn lo64(b: &mut FunctionBuilder, v: Value) -> Value {
    b.ins().ireduce(types::I64, v)
}

fn hi64(b: &mut FunctionBuilder, v: Value) -> Value {
    let s = b.ins().ushr_imm_u(v, 64);
    b.ins().ireduce(types::I64, s)
}

fn zero128(b: &mut FunctionBuilder) -> Value {
    let z = b.ins().iconst(types::I64, 0);
    b.ins().uextend(types::I128, z)
}

/// Widen an `I32`/`I64` shift amount to `I128`.
fn shift_amt(b: &mut FunctionBuilder, v: Value) -> Value {
    b.ins().uextend(types::I128, v)
}

/// High 128 bits of the unsigned 256-bit product `x * y`; schoolbook over four 64-bit limbs (no `umulhi.i128`).
fn umulhi128(b: &mut FunctionBuilder, x: Value, y: Value) -> Value {
    let x0 = lo64(b, x);
    let x1 = hi64(b, x);
    let y0 = lo64(b, y);
    let y1 = hi64(b, y);
    let mul = |b: &mut FunctionBuilder, a: Value, c: Value| {
        let a = b.ins().uextend(types::I128, a);
        let c = b.ins().uextend(types::I128, c);
        b.ins().imul(a, c)
    };
    let p00 = mul(b, x0, y0);
    let p01 = mul(b, x0, y1);
    let p10 = mul(b, x1, y0);
    let p11 = mul(b, x1, y1);

    let mask = const_i128(b, 0, u64::MAX);
    let mid = {
        let c00 = b.ins().ushr_imm_u(p00, 64);
        let l01 = b.ins().band(p01, mask);
        let l10 = b.ins().band(p10, mask);
        let s = b.ins().iadd(c00, l01);
        b.ins().iadd(s, l10)
    };
    let h01 = b.ins().ushr_imm_u(p01, 64);
    let h10 = b.ins().ushr_imm_u(p10, 64);
    let hmid = b.ins().ushr_imm_u(mid, 64);
    let s = b.ins().iadd(p11, h01);
    let s = b.ins().iadd(s, h10);
    b.ins().iadd(s, hmid)
}

/// High 128 bits of `a * y` with `a` signed and `y` unsigned: the unsigned product plus a correction.
fn mulhi_su(b: &mut FunctionBuilder, a: Value, y: Value) -> Value {
    let hi = umulhi128(b, a, y);
    let z = zero128(b);
    let neg = b.ins().icmp(IntCC::SignedLessThan, a, z);
    let corr = b.ins().select(neg, y, z);
    b.ins().isub(hi, corr)
}

/// Reduce `|x|` (raw significand and biased exponent) modulo `pi/2`, returning `(n, r_sig, r_exp, r_sign)`:
/// the nearest quadrant `n = round(|x| / (pi/2))` and the remainder `|r| <= pi/4` as normalised significand, exponent and sign.
/// The caller must have established that `x` is finite and `|x| < 2^63`, which the 256-bit `2/pi` window needs.
fn emit_trig_reduce(b: &mut FunctionBuilder, m: Value, e: Value) -> (Value, Value, Value, Value) {
    let i128 = types::I128;
    let i32t = types::I32;

    // `|x| < 1/2` is its own remainder in quadrant 0; both paths are computed and selected, with shifts clamped.
    let need = b
        .ins()
        .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, e, REDUCE_MIN_EXP);

    // `x = m * 2^E` with `E = e - 16446`; the reduction path has `E` in
    // [-64, -1], so `t = -E` lies in [1, 64].
    let t = {
        let base = b.ins().iconst(i32t, 16446);
        let t = b.ins().isub(base, e);
        let one = b.ins().iconst(i32t, 1);
        let too_small = b.ins().icmp_imm_s(IntCC::SignedLessThan, t, 1);
        let t = b.ins().select(too_small, one, t);
        let c64 = b.ins().iconst(i32t, 64);
        let too_big = b.ins().icmp_imm_s(IntCC::SignedGreaterThan, t, 64);
        b.ins().select(too_big, c64, t)
    };

    // D = floor((2/pi) * 2^(256+E)) = TWO_OVER_PI_Q256 >> t, as four limbs.
    let a_lo = const_i128(b, TWO_OVER_PI_Q256[1], TWO_OVER_PI_Q256[0]);
    let a_hi = const_i128(b, TWO_OVER_PI_Q256[3], TWO_OVER_PI_Q256[2]);
    let t128 = shift_amt(b, t);
    let inv_t = {
        let c128 = b.ins().iconst(i32t, 128);
        let d = b.ins().isub(c128, t);
        shift_amt(b, d)
    };
    let d_lo = {
        let down = b.ins().ushr(a_lo, t128);
        let up = b.ins().ishl(a_hi, inv_t);
        b.ins().bor(down, up)
    };
    let d_hi = b.ins().ushr(a_hi, t128);
    let d_limbs = [lo64(b, d_lo), hi64(b, d_lo), lo64(b, d_hi), hi64(b, d_hi)];

    // U = m * D: a 320-bit product whose limbs 0..3 are the fractional part of
    // `|x| / (pi/2)` (in units of 2^-256) and whose limb 4 is its integer part.
    let m128 = b.ins().uextend(i128, m);
    let mut carry = b.ins().iconst(types::I64, 0);
    let mut frac = [carry; 4];
    for (i, &d) in d_limbs.iter().enumerate() {
        let d128 = b.ins().uextend(i128, d);
        let p = b.ins().imul(m128, d128);
        let c128 = b.ins().uextend(i128, carry);
        let p = b.ins().iadd(p, c128);
        frac[i] = lo64(b, p);
        carry = hi64(b, p);
    }
    let int_part = carry;

    let frac_lo = join128(b, frac[1], frac[0]);
    let frac_hi = join128(b, frac[3], frac[2]);

    // Round the quotient to nearest: a fraction >= 1/2 goes to the next quadrant with a negative remainder.
    let half = {
        let s = b.ins().ushr_imm_u(frac_hi, 127);
        b.ins().ireduce(types::I64, s)
    };
    let half_b = b.ins().icmp_imm_s(IntCC::NotEqual, half, 0);
    let n = b.ins().iadd(int_part, half);

    // |frac - n| as a 256-bit fraction: either `frac` or its two's complement.
    let z = zero128(b);
    let neg_lo = b.ins().isub(z, frac_lo);
    let neg_hi = {
        let borrow = {
            let nz = b.ins().icmp(IntCC::NotEqual, frac_lo, z);
            b.ins().uextend(i128, nz)
        };
        let h = b.ins().isub(z, frac_hi);
        b.ins().isub(h, borrow)
    };
    let mag_lo = b.ins().select(half_b, neg_lo, frac_lo);
    let mag_hi = b.ins().select(half_b, neg_hi, frac_hi);

    // Normalise the magnitude to its top 128 bits, `M`, with `c` leading zeros
    // over the full 256: `|frac - n| = (M / 2^128) * 2^-c`.
    let hi_nz = b.ins().icmp(IntCC::NotEqual, mag_hi, z);
    let c = {
        let ch = clz128(b, mag_hi);
        let cl = {
            let c = clz128(b, mag_lo);
            b.ins().iadd_imm_s(c, 128)
        };
        b.ins().select(hi_nz, ch, cl)
    };
    let c32 = b.ins().ireduce(i32t, c);
    let c128 = shift_amt(b, c);
    let m_from_hi = {
        let up = b.ins().ishl(mag_hi, c128);
        let rest = {
            let c128v = b.ins().iconst(i32t, 128);
            let d = b.ins().isub(c128v, c32);
            let d = shift_amt(b, d);
            let r = b.ins().ushr(mag_lo, d);
            // `c == 0` would be a 128-bit shift, masked to zero by Cranelift; nothing to carry then.
            let c_zero = b.ins().icmp_imm_s(IntCC::Equal, c, 0);
            b.ins().select(c_zero, z, r)
        };
        b.ins().bor(up, rest)
    };
    let m_from_lo = {
        let d = b.ins().iadd_imm_s(c32, -128);
        let d = shift_amt(b, d);
        b.ins().ishl(mag_lo, d)
    };
    let mnorm = b.ins().select(hi_nz, m_from_hi, m_from_lo);

    // |r| = (M / 2^128) * 2^-c * (pi/2); the product lands in [0.785, 1.571)
    // as a Q127 value.
    let pi2 = const_i128(b, PI_OVER_2_Q127.0, PI_OVER_2_Q127.1);
    let w = umulhi128(b, mnorm, pi2);
    let top_set = {
        let s = b.ins().ushr_imm_u(w, 127);
        let s = b.ins().ireduce(types::I64, s);
        b.ins().icmp_imm_s(IntCC::NotEqual, s, 0)
    };
    let k = {
        let k64 = b.ins().iconst(i32t, 64);
        let k63 = b.ins().iconst(i32t, 63);
        b.ins().select(top_set, k64, k63)
    };
    let sig = {
        let sh = shift_amt(b, k);
        let s = b.ins().ushr(w, sh);
        b.ins().ireduce(types::I64, s)
    };
    let round_bit = {
        let km1 = b.ins().iadd_imm_s(k, -1);
        let sh = shift_amt(b, km1);
        let s = b.ins().ushr(w, sh);
        let s = b.ins().ireduce(types::I64, s);
        b.ins().band_imm_u(s, 1)
    };
    let (sig_r, exp_carry) = round_significand(b, sig, round_bit);
    // `|r| = sig * 2^(k - 127 - c)`, i.e. biased exponent 16383 + k - 64 - c.
    let r_exp = {
        let x = b.ins().iadd_imm_s(k, 16383 - 64);
        let x = b.ins().isub(x, c32);
        b.ins().iadd(x, exp_carry)
    };

    // An argument that is an exact multiple of pi/2 reduces to zero, which has
    // no leading bit to normalise against.
    let mag_zero = {
        let l = b.ins().icmp(IntCC::Equal, mag_lo, z);
        let h = b.ins().icmp(IntCC::Equal, mag_hi, z);
        b.ins().band(l, h)
    };
    let zero64 = b.ins().iconst(types::I64, 0);
    let zero32 = b.ins().iconst(i32t, 0);
    let sig_r = b.ins().select(mag_zero, zero64, sig_r);
    let r_exp = b.ins().select(mag_zero, zero32, r_exp);

    let n = b.ins().select(need, n, zero64);
    let r_sig = b.ins().select(need, sig_r, m);
    let r_exp = b.ins().select(need, r_exp, e);
    let r_sign = {
        let no = b.ins().iconst(types::I8, 0);
        b.ins().select(need, half_b, no)
    };
    (n, r_sig, r_exp, r_sign)
}

/// [`emit_f80_trig`]'s `phase` for `cos`: the quadrant is used as reduced.
pub const TRIG_PHASE_COS: i64 = 0;
/// [`emit_f80_trig`]'s `phase` for `sin`: `cos(x - pi/2)` plus the argument's sign.
pub const TRIG_PHASE_SIN: i64 = 1;

/// Emit `cos(a)` or `sin(a)` for a raw 80-bit value, selected by an `I32` `phase` ([`TRIG_PHASE_COS`]/[`TRIG_PHASE_SIN`]).
///
/// `phase` is a runtime value so one outlined helper serves `FSIN`, `FCOS`, `FSINCOS` and `FPTAN`.
/// The caller owns the x87 out-of-range protocol; this assumes `|a| < 2^63` and returns the QNaN indefinite for NaN/infinity.
///
/// Payne-Hanek reduction gives the quadrant and `|r| <= pi/4`; a twelve-term Horner evaluation in `u = r^2` in 128-bit
/// fixed point gives `cos(r)` or `sin(r)/r`, sharing one evaluation. `sin` multiplies by the *normalised* `r`,
/// preserving relative accuracy near multiples of `pi/2`.
///
/// Accuracy: faithful to the 64-bit significand (tests bound the error at 1 ulp). Real x87 hardware reduces against
/// a 66-bit `pi` and is less accurate for large arguments, so bit-exact agreement is not attempted.
pub fn emit_f80_trig(
    b: &mut FunctionBuilder,
    am: Value,
    ase: Value,
    phase: Value,
) -> (Value, Value) {
    let i128 = types::I128;
    let i32t = types::I32;

    let e = exp_of(b, ase);
    let a_nan = is_nan(b, am, ase);
    let a_inf = is_inf(b, am, ase);
    let a_sign = sign_of(b, ase);

    // Reduce against the same |x|: cos is even; sin's oddness is re-applied at the end.
    let (n, r_sig, r_exp, r_sign) = emit_trig_reduce(b, am, e);

    // cos(n*pi/2 + r) is cos(r), -sin(r), -cos(r), sin(r) for n mod 4 = 0..3; sin is one quadrant back.
    // `n - phase >= -1`, so `n + 1` stays non-negative.
    let nq = {
        let p = b.ins().uextend(types::I64, phase);
        b.ins().isub(n, p)
    };
    let use_sin = {
        let o = b.ins().band_imm_u(nq, 1);
        b.ins().icmp_imm_s(IntCC::NotEqual, o, 0)
    };
    let base_sign = {
        let p = b.ins().iadd_imm_s(nq, 1);
        let s = b.ins().ushr_imm_u(p, 1);
        let s = b.ins().band_imm_u(s, 1);
        b.ins().ireduce(i32t, s)
    };

    // u = r^2 as Q127: right shift by `32765 - 2*r_exp` (>= 1 for |r| < 1; saturates to zero for tiny arguments).
    let rsq = {
        let rs = b.ins().uextend(i128, r_sig);
        b.ins().imul(rs, rs)
    };
    let u = {
        let base = b.ins().iconst(i32t, 32765);
        let twice = b.ins().imul_imm_s(r_exp, 2);
        let sh = b.ins().isub(base, twice);
        let vanishes = b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, sh, 128);
        let sh = shift_amt(b, sh);
        let u = b.ins().ushr(rsq, sh);
        let z = zero128(b);
        b.ins().select(vanishes, z, u)
    };

    // Horner over both series: selecting the coefficient per term costs twelve `select`s instead of a second evaluation.
    let coeff = |b: &mut FunctionBuilder, k: usize, use_sin: Value| {
        let c = const_i128(b, COS_COEFFS_Q126[k].0, COS_COEFFS_Q126[k].1);
        let s = const_i128(b, SIN_COEFFS_Q126[k].0, SIN_COEFFS_Q126[k].1);
        b.ins().select(use_sin, s, c)
    };
    let mut p = coeff(b, TRIG_POLY_TERMS - 1, use_sin);
    for k in (0..TRIG_POLY_TERMS - 1).rev() {
        // Q126 * Q127 keeps Q125 in the high half; one shift restores Q126.
        let t = mulhi_su(b, p, u);
        let t = b.ins().ishl_imm_u(t, 1);
        let c = coeff(b, k, use_sin);
        p = b.ins().iadd(t, c);
    }

    // The series value is in [0.7, 1]; normalise to an 80-bit significand and exponent.
    let pc = clz128(b, p);
    let pn = {
        let sh = shift_amt(b, pc);
        b.ins().ishl(p, sh)
    };
    let p_sig = {
        let s = b.ins().ushr_imm_u(pn, 64);
        b.ins().ireduce(types::I64, s)
    };
    let p_round = {
        let s = b.ins().ushr_imm_u(pn, 63);
        let s = b.ins().ireduce(types::I64, s);
        b.ins().band_imm_u(s, 1)
    };
    let (p_sig, p_carry) = round_significand(b, p_sig, p_round);
    let p_exp = {
        let pc32 = b.ins().ireduce(i32t, pc);
        let base = b.ins().iconst(i32t, 16384);
        let x = b.ins().isub(base, pc32);
        b.ins().iadd(x, p_carry)
    };

    // sin(r) = r * (sin(r)/r); cos(r) is the series value itself.
    let (sm, sse) = emit_f80_mul(b, r_sig, r_exp, p_sig, p_exp);
    let vm = b.ins().select(use_sin, sm, p_sig);
    let vse = b.ins().select(use_sin, sse, p_exp);

    let sign = {
        let zero32 = b.ins().iconst(i32t, 0);
        let rs = b.ins().uextend(i32t, r_sign);
        let s = b.ins().select(use_sin, rs, zero32);
        let sign = b.ins().bxor(base_sign, s);
        // sin is odd and carries the argument's sign (which also gives `sin(-0) == -0`); cos does not.
        let is_sin_fn = b.ins().icmp_imm_s(IntCC::NotEqual, phase, 0);
        let arg = b.ins().select(is_sin_fn, a_sign, zero32);
        b.ins().bxor(sign, arg)
    };
    let se = {
        let mag = b.ins().band_imm_u(vse, EXP_MAX);
        compose_se(b, sign, mag)
    };

    // Infinity is invalid and NaN propagates; both give the QNaN indefinite.
    let (qm, qse) = qnan(b);
    let bad = b.ins().bor(a_nan, a_inf);
    let m = b.ins().select(bad, qm, vm);
    let se = b.ins().select(bad, qse, se);
    (m, se)
}


/// `floor(ln(2) * 2^128)`, rounded to nearest, as `(high, low)` halves.
const LN2_Q128: (u64, u64) = (0xB172_17F7_D1CF_79AB, 0xC9E3_B398_03F2_F6AF);

/// `2 / ln(2)` in Q126: turns `atanh` into `log2` (`log2(m) = (2/ln 2) * atanh((m-1)/(m+1))`).
const TWO_OVER_LN2_Q126: (u64, u64) = (0xB8AA_3B29_5C17_F0BB, 0xBE87_FED0_691D_3E89);

/// `floor(sqrt(2) * 2^63)`: a significand above it is halved, keeping `m` in `[sqrt(1/2), sqrt(2)]`.
const SQRT2_SIG: u64 = 0xB504_F333_F9DE_6484;

/// `atanh(s)/s` in `v = s^2`: `1 / (2k+1)`, Q126. Twenty terms leave error below 2^-100 for `|s| <= 3 - 2*sqrt(2)`.
const ATANH_COEFFS_Q126: [(u64, u64); 20] = [
    (0x4000_0000_0000_0000, 0x0000_0000_0000_0000),
    (0x1555_5555_5555_5555, 0x5555_5555_5555_5555),
    (0x0CCC_CCCC_CCCC_CCCC, 0xCCCC_CCCC_CCCC_CCCD),
    (0x0924_9249_2492_4924, 0x9249_2492_4924_9249),
    (0x071C_71C7_1C71_C71C, 0x71C7_1C71_C71C_71C7),
    (0x05D1_745D_1745_D174, 0x5D17_45D1_745D_1746),
    (0x04EC_4EC4_EC4E_C4EC, 0x4EC4_EC4E_C4EC_4EC5),
    (0x0444_4444_4444_4444, 0x4444_4444_4444_4444),
    (0x03C3_C3C3_C3C3_C3C3, 0xC3C3_C3C3_C3C3_C3C4),
    (0x035E_50D7_9435_E50D, 0x7943_5E50_D794_35E5),
    (0x030C_30C3_0C30_C30C, 0x30C3_0C30_C30C_30C3),
    (0x02C8_590B_2164_2C85, 0x90B2_1642_C859_0B21),
    (0x028F_5C28_F5C2_8F5C, 0x28F5_C28F_5C28_F5C3),
    (0x025E_D097_B425_ED09, 0x7B42_5ED0_97B4_25ED),
    (0x0234_F72C_234F_72C2, 0x34F7_2C23_4F72_C235),
    (0x0210_8421_0842_1084, 0x2108_4210_8421_0842),
    (0x01F0_7C1F_07C1_F07C, 0x1F07_C1F0_7C1F_07C2),
    (0x01D4_1D41_D41D_41D4, 0x1D41_D41D_41D4_1D42),
    (0x01BA_CF91_4C1B_ACF9, 0x14C1_BACF_914C_1BAD),
    (0x01A4_1A41_A41A_41A4, 0x1A41_A41A_41A4_1A42),
];

/// `expm1(t)/t`: `1 / (k+1)!`, Q126. Twenty-seven terms leave error below 2^-100 for `|t| <= ln 2`.
const EXPM1_COEFFS_Q126: [(u64, u64); 27] = [
    (0x4000_0000_0000_0000, 0x0000_0000_0000_0000),
    (0x2000_0000_0000_0000, 0x0000_0000_0000_0000),
    (0x0AAA_AAAA_AAAA_AAAA, 0xAAAA_AAAA_AAAA_AAAB),
    (0x02AA_AAAA_AAAA_AAAA, 0xAAAA_AAAA_AAAA_AAAB),
    (0x0088_8888_8888_8888, 0x8888_8888_8888_8889),
    (0x0016_C16C_16C1_6C16, 0xC16C_16C1_6C16_C16C),
    (0x0003_4034_0340_3403, 0x4034_0340_3403_4034),
    (0x0000_6806_8068_0680, 0x6806_8068_0680_6807),
    (0x0000_0B8E_F1D2_AB63, 0x99C7_D560_E447_2801),
    (0x0000_0127_E4FB_7789, 0xF5C7_2EF0_16D3_EA66),
    (0x0000_001A_E645_67F5, 0x44E3_8FE7_47E4_B838),
    (0x0000_0002_3DDB_1DFF, 0x1B12_F6A8_9B53_0F5A),
    (0x0000_0000_2C24_8C27, 0x50DA_12F9_4706_63A4),
    (0x0000_0000_0327_2E95, 0x180F_93A4_175B_E28C),
    (0x0000_0000_0035_CFE7, 0xCE67_703E_23B0_CAD6),
    (0x0000_0000_0003_5CFE, 0x7CE6_7703_E23B_0CAD),
    (0x0000_0000_0000_32A5, 0x8EE0_615A_94D6_4C0A),
    (0x0000_0000_0000_02D0, 0x4F0C_772F_B2EF_7601),
    (0x0000_0000_0000_0025, 0xE936_8D02_82AE_4994),
    (0x0000_0000_0000_0001, 0xE542_BA40_2022_507B),
    (0x0000_0000_0000_0000, 0x171B_8EF6_DCF5_718C),
    (0x0000_0000_0000_0000, 0x010C_E396_DB7F_8529),
    (0x0000_0000_0000_0000, 0x000B_B0DA_098B_1C0D),
    (0x0000_0000_0000_0000, 0x0000_7CB3_C065_CBD6),
    (0x0000_0000_0000_0000, 0x0000_04FC_F337_4598),
    (0x0000_0000_0000_0000, 0x0000_0031_1D0B_F8D5),
    (0x0000_0000_0000_0000, 0x0000_0001_D1AB_1C2E),
];

/// Fixed-point position of `log2(x)` when `x` has a nonzero binary exponent: 15 integer bits cover every exponent.
const LOG2_INT_FRAC_BITS: i64 = 110;

/// Normalise a raw significand and biased exponent (denormals and unnormals included) to an integer bit at 63,
/// returning `(significand, unbiased exponent)`. The significand must be nonzero.
fn normalize_f80(b: &mut FunctionBuilder, m: Value, e: Value) -> (Value, Value) {
    let lz = b.ins().clz(m);
    let sig = b.ins().ishl(m, lz);
    // A denormal's exponent field is 0 but its scale is that of 1.
    let is_denormal = b.ins().icmp_imm_s(IntCC::Equal, e, 0);
    let one = b.ins().iconst(types::I32, 1);
    let e = b.ins().select(is_denormal, one, e);
    let lz = b.ins().ireduce(types::I32, lz);
    let e = b.ins().isub(e, lz);
    (sig, b.ins().iadd_imm_s(e, -BIAS))
}

/// `x >> amount` for an `I128`, zero once `amount >= 128` (Cranelift masks the shift amount).
fn ushr128_saturating(b: &mut FunctionBuilder, x: Value, amount: Value) -> Value {
    let vanishes = b
        .ins()
        .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, amount, 128);
    let sh = shift_amt(b, amount);
    let shifted = b.ins().ushr(x, sh);
    let z = zero128(b);
    b.ins().select(vanishes, z, shifted)
}

/// `floor(n * 2^128 / d)` for `n < d < 2^127`, by restoring division; the fraction a 128-bit quotient can hold.
fn ufrac128(b: &mut FunctionBuilder, n: Value, d: Value) -> Value {
    let i128 = types::I128;
    let loop_b = b.create_block();
    b.append_block_param(loop_b, types::I64);
    b.append_block_param(loop_b, i128);
    b.append_block_param(loop_b, i128);
    let exit = b.create_block();
    b.append_block_param(exit, i128);

    let k0 = b.ins().iconst(types::I64, 0);
    let q0 = zero128(b);
    b.ins().jump(loop_b, &[k0.into(), q0.into(), n.into()]);

    b.switch_to_block(loop_b);
    let k = b.block_params(loop_b)[0];
    let q = b.block_params(loop_b)[1];
    let r = b.block_params(loop_b)[2];
    let r = b.ins().ishl_imm_u(r, 1);
    let ge = b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, r, d);
    let r_sub = b.ins().isub(r, d);
    let r = b.ins().select(ge, r_sub, r);
    let q = b.ins().ishl_imm_u(q, 1);
    let bit = b.ins().uextend(i128, ge);
    let q = b.ins().bor(q, bit);
    let k = b.ins().iadd_imm_s(k, 1);
    let more = b.ins().icmp_imm_s(IntCC::NotEqual, k, 128);
    b.ins().brif(
        more,
        loop_b,
        &[k.into(), q.into(), r.into()],
        exit,
        &[q.into()],
    );

    b.switch_to_block(exit);
    b.seal_block(loop_b);
    b.seal_block(exit);
    b.block_params(exit)[0]
}

/// Round a nonzero 128-bit value to a 64-bit significand, ties to even.
/// Returns `(significand, leading zeros shifted out, exponent carry)`.
fn round_to_significand(b: &mut FunctionBuilder, x: Value) -> (Value, Value, Value) {
    let lz = clz128(b, x);
    let xn = {
        let sh = shift_amt(b, lz);
        b.ins().ishl(x, sh)
    };
    let sig = hi64(b, xn);
    let low = lo64(b, xn);
    let guard = b.ins().ushr_imm_u(low, 63);
    let sticky = {
        let rest = b.ins().band_imm_u(low, FRAC_MASK);
        let nz = b.ins().icmp_imm_s(IntCC::NotEqual, rest, 0);
        b.ins().uextend(types::I64, nz)
    };
    let lsb = b.ins().band_imm_u(sig, 1);
    let inc = {
        let tie_break = b.ins().bor(sticky, lsb);
        b.ins().band(guard, tie_break)
    };
    let (sig, carry) = round_significand(b, sig, inc);
    let lz = b.ins().ireduce(types::I32, lz);
    (sig, lz, carry)
}

/// Assemble a finite result from a rounded significand and a biased exponent that may be out of range.
fn finish_f80(b: &mut FunctionBuilder, sign: Value, sig: Value, exp: Value) -> (Value, Value) {
    let field = b.ins().band_imm_u(exp, EXP_MAX);
    let se = compose_se(b, sign, field);
    clamp_over_under(b, sign, exp, sig, se)
}

/// `|log2(x)|` for a finite `x > 0` as `(magnitude, scale, negative)`: the value is `magnitude * 2^scale`.
/// The magnitude is zero only for `x == 1`.
///
/// `x = m * 2^e` with `m` in `[sqrt(1/2), sqrt(2)]`, then `log2(m) = (2/ln 2) * atanh(s)` with
/// `s = (m-1)/(m+1)`, `|s| <= 3 - 2*sqrt(2)`; `s` is kept normalised so `x` near 1 loses no relative accuracy.
fn emit_log2_fixed(b: &mut FunctionBuilder, xm: Value, xe: Value) -> (Value, Value, Value) {
    let i128 = types::I128;
    let i32t = types::I32;
    let (sig, e) = normalize_f80(b, xm, xe);
    let halve = b
        .ins()
        .icmp_imm_u(IntCC::UnsignedGreaterThan, sig, SQRT2_SIG as i64);
    let e = {
        let step = b.ins().uextend(i32t, halve);
        b.ins().iadd(e, step)
    };

    // m in Q125, exactly: the significand's 63 fraction bits fit with room to halve.
    let mq = {
        let wide = b.ins().uextend(i128, sig);
        let at_62 = b.ins().ishl_imm_u(wide, 62);
        let at_61 = b.ins().ishl_imm_u(wide, 61);
        b.ins().select(halve, at_61, at_62)
    };
    let one = const_i128(b, 1 << 61, 0);
    let below_one = b.ins().icmp(IntCC::UnsignedLessThan, mq, one);
    let num = {
        let down = b.ins().isub(one, mq);
        let up = b.ins().isub(mq, one);
        b.ins().select(below_one, down, up)
    };
    let den = b.ins().iadd(mq, one);

    // s = sn * 2^-k with sn = num' / den in [1/2, 1) as Q128; `|s| < 1/4` makes k >= 1.
    let num_zero = {
        let z = zero128(b);
        b.ins().icmp(IntCC::Equal, num, z)
    };
    let k = {
        let ln = clz128(b, num);
        let ld = clz128(b, den);
        let k = b.ins().isub(ln, ld);
        let k0 = b.ins().iconst(types::I64, 0);
        b.ins().select(num_zero, k0, k)
    };
    let shifted = {
        let sh = shift_amt(b, k);
        b.ins().ishl(num, sh)
    };
    let overshoot = b
        .ins()
        .icmp(IntCC::UnsignedGreaterThanOrEqual, shifted, den);
    let num_n = {
        let halved = b.ins().ushr_imm_u(shifted, 1);
        b.ins().select(overshoot, halved, shifted)
    };
    let k = {
        let back = b.ins().uextend(types::I64, overshoot);
        b.ins().isub(k, back)
    };
    let sn = ufrac128(b, num_n, den);

    // v = s^2 as Q128.
    let v = {
        let sq = umulhi128(b, sn, sn);
        let twice_k = b.ins().imul_imm_s(k, 2);
        ushr128_saturating(b, sq, twice_k)
    };
    let mut p = const_i128(b, ATANH_COEFFS_Q126[19].0, ATANH_COEFFS_Q126[19].1);
    for &(hi, lo) in ATANH_COEFFS_Q126[..19].iter().rev() {
        let t = umulhi128(b, p, v);
        let c = const_i128(b, hi, lo);
        p = b.ins().iadd(t, c);
    }
    // |log2(m)| * 2^k as Q124: Q128 * Q126 -> Q126, then * Q126 -> Q124.
    let lm = {
        let atanh = umulhi128(b, sn, p);
        let k_const = const_i128(b, TWO_OVER_LN2_Q126.0, TWO_OVER_LN2_Q126.1);
        umulhi128(b, atanh, k_const)
    };

    let e_zero = b.ins().icmp_imm_s(IntCC::Equal, e, 0);
    // e == 0: the value is lm * 2^(-124 - k).
    let near_scale = {
        let k32 = b.ins().ireduce(i32t, k);
        let base = b.ins().iconst(i32t, -124);
        b.ins().isub(base, k32)
    };
    // e != 0: |log2 x| >= 1/2, so a fixed point with 15 integer bits keeps full precision.
    let (far_mag, far_neg) = {
        let ew = b.ins().sextend(types::I64, e);
        let ew = b.ins().sextend(i128, ew);
        let int_part = b.ins().ishl_imm_u(ew, LOG2_INT_FRAC_BITS);
        let align = b.ins().iadd_imm_s(k, 124 - LOG2_INT_FRAC_BITS);
        let frac = ushr128_saturating(b, lm, align);
        let minus = b.ins().isub(int_part, frac);
        let plus = b.ins().iadd(int_part, frac);
        let fixed = b.ins().select(below_one, minus, plus);
        let z = zero128(b);
        let neg = b.ins().icmp(IntCC::SignedLessThan, fixed, z);
        let negated = b.ins().ineg(fixed);
        (b.ins().select(neg, negated, fixed), neg)
    };
    let far_scale = b.ins().iconst(i32t, -LOG2_INT_FRAC_BITS);

    let mag = b.ins().select(e_zero, lm, far_mag);
    let scale = b.ins().select(e_zero, near_scale, far_scale);
    let negative = b.ins().select(e_zero, below_one, far_neg);
    (mag, scale, negative)
}

/// Emit `y * log2(x)` (`FYL2X`, with `x` in `ST(0)` and `y` in `ST(1)`) for raw 80-bit values.
///
/// `log2(x)` is formed in 128-bit fixed point by [`emit_log2_fixed`] and multiplied by `y` with one rounding.
/// Accuracy: faithful to the 64-bit significand, not correctly rounded.
/// Invalid operations (`x < 0`, `0 * inf`, `inf * 0`) and NaN operands give the QNaN indefinite.
pub fn emit_f80_yl2x(
    b: &mut FunctionBuilder,
    xm: Value,
    xse: Value,
    ym: Value,
    yse: Value,
) -> (Value, Value) {
    let i32t = types::I32;
    let xe = exp_of(b, xse);
    let ye = exp_of(b, yse);
    let x_sign = sign_of(b, xse);
    let y_sign = sign_of(b, yse);
    let x_nan = is_nan(b, xm, xse);
    let y_nan = is_nan(b, ym, yse);
    let x_inf = is_inf(b, xm, xse);
    let y_inf = is_inf(b, ym, yse);
    let x_zero = is_zero(b, xm, xse);
    let y_zero = is_zero(b, ym, yse);
    let x_one = {
        let m1 = b.ins().icmp_imm_u(IntCC::Equal, xm, INT_BIT);
        let e1 = b.ins().icmp_imm_s(IntCC::Equal, xse, BIAS);
        b.ins().band(m1, e1)
    };

    let (mag, scale, l_neg) = emit_log2_fixed(b, xm, xe);
    let l_lz = clz128(b, mag);
    let l_norm = {
        let sh = shift_amt(b, l_lz);
        b.ins().ishl(mag, sh)
    };
    // Unbiased exponent of log2(x) with its significand normalised to [1, 2).
    let l_exp = {
        let lz = b.ins().ireduce(i32t, l_lz);
        let e = b.ins().iadd_imm_s(scale, 127);
        b.ins().isub(e, lz)
    };
    let (y_sig, y_exp) = normalize_f80(b, ym, ye);
    // Significand product in [1, 4) is r / 2^126.
    let r = {
        let wide = b.ins().uextend(types::I128, y_sig);
        let wide = b.ins().ishl_imm_u(wide, 64);
        umulhi128(b, l_norm, wide)
    };
    let (sig, lz, carry) = round_to_significand(b, r);
    let exp = {
        let e = b.ins().iadd(l_exp, y_exp);
        let e = b.ins().iadd_imm_s(e, BIAS + 1);
        let e = b.ins().isub(e, lz);
        b.ins().iadd(e, carry)
    };
    let l_neg = b.ins().uextend(i32t, l_neg);
    let sign = b.ins().bxor(l_neg, y_sign);
    let (mut m, mut se) = finish_f80(b, sign, sig, exp);

    let mut pick = |b: &mut FunctionBuilder, cond: Value, (vm, vse): (Value, Value)| {
        m = b.ins().select(cond, vm, m);
        se = b.ins().select(cond, vse, se);
    };
    // 0 < x < 1 flips the sign of y's zero or infinity.
    let x_below_one = {
        let e_low = b.ins().icmp_imm_s(IntCC::SignedLessThan, xse, BIAS);
        let not_zero = b.ins().bxor_imm_u(x_zero, 1);
        b.ins().band(e_low, not_zero)
    };
    let flipped = {
        let f = b.ins().uextend(i32t, x_below_one);
        b.ins().bxor(y_sign, f)
    };
    let not_y_sign = b.ins().bxor_imm_u(y_sign, 1);
    let x_neg = {
        let neg = b.ins().icmp_imm_s(IntCC::NotEqual, x_sign, 0);
        let not_zero = b.ins().bxor_imm_u(x_zero, 1);
        b.ins().band(neg, not_zero)
    };
    let x_finite_pos = {
        let special = b.ins().bor(x_inf, x_nan);
        let special = b.ins().bor(special, x_zero);
        let special = b.ins().bor(special, x_neg);
        b.ins().bxor_imm_u(special, 1)
    };

    let one_and_y = b.ins().band(x_one, x_finite_pos);
    let v = signed_zero(b, y_sign);
    pick(b, one_and_y, v);
    let finite_y_zero = b.ins().band(x_finite_pos, y_zero);
    let v = signed_zero(b, flipped);
    pick(b, finite_y_zero, v);
    let finite_y_inf = b.ins().band(x_finite_pos, y_inf);
    let v = inf(b, flipped);
    pick(b, finite_y_inf, v);
    let x_pos_inf = {
        let pos = b.ins().icmp_imm_s(IntCC::Equal, x_sign, 0);
        b.ins().band(x_inf, pos)
    };
    let v = inf(b, y_sign);
    pick(b, x_pos_inf, v);
    let v = inf(b, not_y_sign);
    pick(b, x_zero, v);

    let invalid = {
        let one_inf = b.ins().band(x_one, y_inf);
        let inf_zero = b.ins().band(x_pos_inf, y_zero);
        let zero_zero = b.ins().band(x_zero, y_zero);
        let any = b.ins().bor(one_inf, inf_zero);
        let any = b.ins().bor(any, zero_zero);
        let any = b.ins().bor(any, x_neg);
        let any = b.ins().bor(any, x_nan);
        b.ins().bor(any, y_nan)
    };
    let v = qnan(b);
    pick(b, invalid, v);
    (m, se)
}

/// Emit `2^x - 1` (`F2XM1`) for a raw 80-bit value.
///
/// With `t = x * ln 2` in 128-bit fixed point, `2^x - 1 = t * (expm1(t)/t)`, the series positive and in
/// `[0.72, 1.45]`, so small `x` keep their relative accuracy. Accuracy: faithful, not correctly rounded.
/// The result is undefined outside `[-1, 1]` on x87; this gives the QNaN indefinite there, as for NaN.
/// `-inf` gives `-1` and `+inf` gives `+inf`.
pub fn emit_f80_2xm1(b: &mut FunctionBuilder, am: Value, ase: Value) -> (Value, Value) {
    let i128 = types::I128;
    let i32t = types::I32;
    let e = exp_of(b, ase);
    let sign = sign_of(b, ase);
    let a_nan = is_nan(b, am, ase);
    let a_inf = is_inf(b, am, ase);
    let a_zero = is_zero(b, am, ase);

    let (sig, x_exp) = normalize_f80(b, am, e);
    // `|x| <= 1`, and so `x_exp <= 0` on the path that is kept.
    let in_range = {
        let below = b.ins().icmp_imm_s(IntCC::SignedLessThan, e, BIAS);
        let at_bias = b.ins().icmp_imm_s(IntCC::Equal, e, BIAS);
        let exact_one = b.ins().icmp_imm_u(IntCC::Equal, am, INT_BIT);
        let one = b.ins().band(at_bias, exact_one);
        b.ins().bor(below, one)
    };

    // t = T / 2^127 * 2^x_exp with T in [ln 2, 2 ln 2) * 2^127.
    let t_sig = {
        let wide = b.ins().uextend(i128, sig);
        let wide = b.ins().ishl_imm_u(wide, 64);
        let ln2 = const_i128(b, LN2_Q128.0, LN2_Q128.1);
        umulhi128(b, wide, ln2)
    };
    let t_fixed = {
        let right = b.ins().ineg(x_exp);
        let right = b.ins().sextend(types::I64, right);
        let magnitude = ushr128_saturating(b, t_sig, right);
        let negated = b.ins().ineg(magnitude);
        let negative = b.ins().icmp_imm_s(IntCC::NotEqual, sign, 0);
        b.ins().select(negative, negated, magnitude)
    };
    let last = EXPM1_COEFFS_Q126.len() - 1;
    let mut p = const_i128(b, EXPM1_COEFFS_Q126[last].0, EXPM1_COEFFS_Q126[last].1);
    for &(hi, lo) in EXPM1_COEFFS_Q126[..last].iter().rev() {
        // Q127 * Q126 keeps Q125 in the high half; one shift restores Q126.
        let t = mulhi_su(b, t_fixed, p);
        let t = b.ins().ishl_imm_u(t, 1);
        let c = const_i128(b, hi, lo);
        p = b.ins().iadd(t, c);
    }
    let s_lz = clz128(b, p);
    let s_norm = {
        let sh = shift_amt(b, s_lz);
        b.ins().ishl(p, sh)
    };
    let r = umulhi128(b, t_sig, s_norm);
    let (rsig, lz, carry) = round_to_significand(b, r);
    let exp = {
        let s_lz = b.ins().ireduce(i32t, s_lz);
        let e = b.ins().iadd_imm_s(x_exp, BIAS + 2);
        let e = b.ins().isub(e, s_lz);
        let e = b.ins().isub(e, lz);
        b.ins().iadd(e, carry)
    };
    let (mut m, mut se) = finish_f80(b, sign, rsig, exp);

    let mut pick = |b: &mut FunctionBuilder, cond: Value, (vm, vse): (Value, Value)| {
        m = b.ins().select(cond, vm, m);
        se = b.ins().select(cond, vse, se);
    };
    let out_of_range = b.ins().bxor_imm_u(in_range, 1);
    let v = qnan(b);
    pick(b, out_of_range, v);
    let v = signed_zero(b, sign);
    pick(b, a_zero, v);
    let minus_one = {
        let m1 = b.ins().iconst(types::I64, INT_BIT);
        let e1 = b.ins().iconst(i32t, BIAS);
        let s1 = b.ins().iconst(i32t, 1);
        (m1, compose_se(b, s1, e1))
    };
    let neg = b.ins().icmp_imm_s(IntCC::NotEqual, sign, 0);
    let neg_inf = b.ins().band(a_inf, neg);
    pick(b, neg_inf, minus_one);
    let pos_inf = b.ins().band_not(a_inf, neg);
    let v = inf(b, sign);
    pick(b, pos_inf, v);
    let v = qnan(b);
    pick(b, a_nan, v);
    (m, se)
}

/// One 80-bit softfloat kernel, emitted **once** into a shared helper and `call`ed from every x87 site.
/// The helper body is the corresponding `emit_f80_*`, so inline and outlined emission are bit-identical.
/// `Sub` is its own kernel (the flip is one `bxor`, not worth a second call); `FSUBR`/`FDIVR` swap arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum F80Kernel {
    Add,
    Sub,
    Mul,
    Div,
    Sqrt,
    /// Sine or cosine selected by a third `phase` argument, on `|x| < 2^63` (see [`emit_f80_trig`]).
    Trig,
    /// Ordered compare, returning the `(unordered, equal, less_than)` triple.
    Cmp,
    /// `y * log2(x)`, `x` first (see [`emit_f80_yl2x`]).
    Yl2x,
    /// `2^x - 1` (see [`emit_f80_2xm1`]).
    Exp2m1,
}

pub const F80_KERNELS: [F80Kernel; 9] = [
    F80Kernel::Add,
    F80Kernel::Sub,
    F80Kernel::Mul,
    F80Kernel::Div,
    F80Kernel::Sqrt,
    F80Kernel::Trig,
    F80Kernel::Cmp,
    F80Kernel::Yl2x,
    F80Kernel::Exp2m1,
];

impl F80Kernel {
    /// Helper symbol; stable and namespaced so AOT regions linked together share one copy.
    pub fn symbol(self) -> &'static str {
        match self {
            F80Kernel::Add => "__microlift_f80_add",
            F80Kernel::Sub => "__microlift_f80_sub",
            F80Kernel::Mul => "__microlift_f80_mul",
            F80Kernel::Div => "__microlift_f80_div",
            F80Kernel::Sqrt => "__microlift_f80_sqrt",
            F80Kernel::Trig => "__microlift_f80_trig",
            F80Kernel::Cmp => "__microlift_f80_cmp",
            F80Kernel::Yl2x => "__microlift_f80_yl2x",
            F80Kernel::Exp2m1 => "__microlift_f80_2xm1",
        }
    }

    /// Number of 80-bit operands (one `(mant, se)` pair each).
    fn operand_count(self) -> usize {
        match self {
            F80Kernel::Sqrt | F80Kernel::Trig | F80Kernel::Exp2m1 => 1,
            _ => 2,
        }
    }

    /// `(I64 mant, I32 se)` per operand; the result is an 80-bit pair or, for [`F80Kernel::Cmp`], three `I8` predicates.
    pub fn signature(self, call_conv: CallConv) -> Signature {
        let mut sig = Signature::new(call_conv);
        for _ in 0..self.operand_count() {
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I32));
        }
        if self == F80Kernel::Trig {
            // The quadrant phase selecting sin vs cos.
            sig.params.push(AbiParam::new(types::I32));
        }
        match self {
            F80Kernel::Cmp => {
                for _ in 0..3 {
                    sig.returns.push(AbiParam::new(types::I8));
                }
            }
            _ => {
                sig.returns.push(AbiParam::new(types::I64));
                sig.returns.push(AbiParam::new(types::I32));
            }
        }
        sig
    }

    /// Emit the kernel's body into `b` (already given [`signature`](Self::signature));
    /// the `emit_f80_*` builders leave the builder in the block holding the result.
    pub fn build_body(self, b: &mut FunctionBuilder) {
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        b.seal_block(entry);
        let p: Vec<Value> = b.block_params(entry).to_vec();

        match self {
            F80Kernel::Cmp => {
                let (unord, eq, lt) = emit_f80_cmp(b, p[0], p[1], p[2], p[3]);
                b.ins().return_(&[unord, eq, lt]);
            }
            F80Kernel::Sqrt => {
                let (m, se) = emit_f80_sqrt(b, p[0], p[1]);
                b.ins().return_(&[m, se]);
            }
            F80Kernel::Exp2m1 => {
                let (m, se) = emit_f80_2xm1(b, p[0], p[1]);
                b.ins().return_(&[m, se]);
            }
            F80Kernel::Trig => {
                let (m, se) = emit_f80_trig(b, p[0], p[1], p[2]);
                b.ins().return_(&[m, se]);
            }
            _ => {
                let (m, se) = match self {
                    F80Kernel::Add => emit_f80_add(b, p[0], p[1], p[2], p[3]),
                    F80Kernel::Sub => emit_f80_sub(b, p[0], p[1], p[2], p[3]),
                    F80Kernel::Mul => emit_f80_mul(b, p[0], p[1], p[2], p[3]),
                    F80Kernel::Div => emit_f80_div(b, p[0], p[1], p[2], p[3]),
                    F80Kernel::Yl2x => emit_f80_yl2x(b, p[0], p[1], p[2], p[3]),
                    F80Kernel::Sqrt | F80Kernel::Trig | F80Kernel::Cmp | F80Kernel::Exp2m1 => {
                        unreachable!("handled above")
                    }
                };
                b.ins().return_(&[m, se]);
            }
        }
    }
}
