//! DIV/IDIV against a 128-bit reference model, over every width, both dividend shapes and both #DE modes.
use cranelift::codegen::isa::CallConv;
use microlift::arch::x86_64::X86_64;
use microlift::backend::ArtifactBackend;
use microlift::core::optimize::{Optimization, Optimizations};
use microlift::core::{LifterConfig, lift_to_function};
use microlift::testkit::prelude::*;
use microlift::testkit::rng::Rng;

const CASES: usize = 4000;

#[derive(Clone, Copy, Debug)]
struct Division {
    bits: u32,
    signed: bool,
}

impl Division {
    /// `div/idiv cl|cx|ecx|rcx ; ret`
    fn bytes(self) -> Vec<u8> {
        let modrm = if self.signed { 0xF9 } else { 0xF1 };
        match self.bits {
            8 => vec![0xF6, modrm, 0xC3],
            16 => vec![0x66, 0xF7, modrm, 0xC3],
            32 => vec![0xF7, modrm, 0xC3],
            64 => vec![0x48, 0xF7, modrm, 0xC3],
            _ => unreachable!(),
        }
    }

    fn mask(self) -> u128 {
        (1u128 << self.bits) - 1
    }

    fn sign_extend(self, v: u128) -> i128 {
        let shift = 128 - self.bits;
        ((v << shift) as i128) >> shift
    }

    /// `(quotient, remainder)` truncated to the operand width, and whether x86 raises #DE.
    fn reference(self, hi: u64, lo: u64, d: u64) -> Option<(u64, u64, bool)> {
        let (hi, lo, d) = (
            hi as u128 & self.mask(),
            lo as u128 & self.mask(),
            d as u128 & self.mask(),
        );
        if d == 0 {
            return None;
        }
        let n = (hi << self.bits) | lo;
        let (q, r, fits) = if self.signed {
            let n = if self.bits == 64 {
                n as i128
            } else {
                Division {
                    bits: self.bits * 2,
                    ..self
                }
                .sign_extend(n)
            };
            let d = self.sign_extend(d);
            let q = n.wrapping_div(d);
            let r = n.wrapping_rem(d);
            let fits =
                self.sign_extend(q as u128 & self.mask()) == q && !(n == i128::MIN && d == -1);
            (q as u128, r as u128, fits)
        } else {
            (n / d, n % d, n / d <= self.mask())
        };
        Some((
            q as u64 & self.mask() as u64,
            r as u64 & self.mask() as u64,
            fits,
        ))
    }
}

fn read_acc(ctx: &RegisterContext, bits: u32) -> (u64, u64) {
    match bits {
        8 => (ctx.rax >> 8 & 0xFF, ctx.rax & 0xFF),
        _ => (ctx.rdx, ctx.rax),
    }
}

fn write_acc(ctx: &mut RegisterContext, bits: u32, hi: u64, lo: u64) {
    if bits == 8 {
        ctx.rax = (ctx.rax & !0xFFFF) | (hi & 0xFF) << 8 | lo & 0xFF;
    } else {
        ctx.rdx = hi;
        ctx.rax = lo;
    }
}

/// Values that stress normalization (top bit set or clear), digit boundaries and the `MIN / -1` corner.
fn interesting(rng: &mut Rng, bits: u32) -> u64 {
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1 << bits) - 1
    };
    let half = 1u64 << (bits - 1);
    let picks = [
        0,
        1,
        2,
        mask,
        mask - 1,
        half,
        half - 1,
        half + 1,
        0xFFFF_FFFF & mask,
        (1u64 << 32.min(bits - 1)) & mask,
    ];
    match rng.below(4) {
        0 => picks[rng.below(picks.len())],
        1 => rng.next_u64() >> rng.below(bits as usize) & mask,
        _ => rng.next_u64() & mask,
    }
}

/// A high half that sign- or zero-extends `lo` half the time, so both the narrow and the wide path run.
fn high_half(rng: &mut Rng, division: Division, lo: u64, d: u64) -> u64 {
    let mask = division.mask() as u64;
    match rng.below(4) {
        0 if division.signed => {
            (division.sign_extend(lo as u128 & division.mask()) >> division.bits) as u64 & mask
        }
        0 => 0,
        // Just below the divisor's magnitude: the largest quotients that still fit.
        1 => {
            let magnitude = if division.signed {
                division
                    .sign_extend(d as u128 & division.mask())
                    .unsigned_abs() as u64
            } else {
                d & mask
            };
            magnitude.wrapping_sub(1 + rng.below(2) as u64) & mask
        }
        _ => interesting(rng, division.bits),
    }
}

fn check(division: Division, optimizations: Optimizations) {
    let guarded = !optimizations.allows(Optimization::UnsafeImpreciseDivisionExceptions);
    let bytes = division.bytes();
    let mut harness = LiftTest::new(&bytes)
        .optimizations(optimizations)
        .compile()
        .expect("compile");
    let initial = harness.ctx;
    let mut rng = Rng::new(division.bits as u64 * 2 + division.signed as u64);

    for _ in 0..CASES {
        let lo = interesting(&mut rng, division.bits);
        let d = interesting(&mut rng, division.bits);
        let hi = high_half(&mut rng, division, lo, d);
        let Some((q, r, fits)) = division.reference(hi, lo, d) else {
            continue;
        };
        harness.ctx = initial;
        write_acc(&mut harness.ctx, division.bits, hi, lo);
        harness.ctx.rcx = d;
        let exit = harness.enter();
        let case = format!("{division:?} {hi:#x}:{lo:#x} / {d:#x}");

        if guarded && !fits {
            assert_eq!(exit, ExitReason::DivideError, "{case}");
            assert_eq!(
                read_acc(&harness.ctx, division.bits),
                (hi, lo),
                "{case}: a fault commits nothing"
            );
        } else {
            assert_eq!(exit, ExitReason::Return, "{case}");
            assert_eq!(read_acc(&harness.ctx, division.bits), (r, q), "{case}");
        }
    }
}

const DIVISIONS: [Division; 8] = [
    Division {
        bits: 8,
        signed: false,
    },
    Division {
        bits: 8,
        signed: true,
    },
    Division {
        bits: 16,
        signed: false,
    },
    Division {
        bits: 16,
        signed: true,
    },
    Division {
        bits: 32,
        signed: false,
    },
    Division {
        bits: 32,
        signed: true,
    },
    Division {
        bits: 64,
        signed: false,
    },
    Division {
        bits: 64,
        signed: true,
    },
];

#[test]
fn divisions_match_the_reference_or_fault() {
    for division in DIVISIONS {
        check(division, Optimizations::none());
    }
}

#[test]
fn divisions_without_guards_truncate_an_overflowing_quotient() {
    let unguarded = Optimizations::none().with(Optimization::UnsafeImpreciseDivisionExceptions);
    for division in DIVISIONS {
        check(division, unguarded);
    }
}

#[test]
fn int_min_over_neg_one_faults_at_every_width() {
    for division in DIVISIONS.into_iter().filter(|d| d.signed) {
        let mask = division.mask() as u64;
        let mut harness = LiftTest::new(&division.bytes()).compile().expect("compile");
        write_acc(
            &mut harness.ctx,
            division.bits,
            mask,
            1 << (division.bits - 1),
        );
        harness.ctx.rcx = mask;
        assert_eq!(harness.enter(), ExitReason::DivideError, "{division:?}");
    }
}

fn code_len(bytes: &[u8], triple: &str) -> usize {
    let mut func =
        lift_to_function::<X86_64>(bytes, 0x1000, LifterConfig::default()).expect("lift");
    func.signature.call_conv = CallConv::SystemV;
    ArtifactBackend::compile_to_raw(func, Some(triple), Some(Opt::Speed.flags()))
        .expect("compile")
        .len()
}

/// Size check: the double-width path must fold away when the high half is the low half's extension.
#[test]
fn an_extended_dividend_sheds_the_double_width_path() {
    const CQO_IDIV: &[u8] = &[0x48, 0x99, 0x48, 0xF7, 0xF9, 0xC3];
    const IDIV: &[u8] = &[0x48, 0xF7, 0xF9, 0xC3];
    const XOR_DIV: &[u8] = &[0x31, 0xD2, 0x48, 0xF7, 0xF1, 0xC3];
    const DIV: &[u8] = &[0x48, 0xF7, 0xF1, 0xC3];
    for triple in ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"] {
        for (name, extended, general) in [
            ("cqo; idiv", CQO_IDIV, IDIV),
            ("xor edx; div", XOR_DIV, DIV),
        ] {
            let (extended, general) = (code_len(extended, triple), code_len(general, triple));
            assert!(
                extended * 2 < general,
                "{name} on {triple}: {extended} bytes should be well under the general form's {general}"
            );
        }
    }
}
