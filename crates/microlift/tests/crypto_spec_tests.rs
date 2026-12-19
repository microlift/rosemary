//! AES-NI, `PCLMULQDQ` and `CRC32` as their Cranelift opcodes ([`Spec::Aes`],
//! [`Spec::CarrylessMultiply`], [`Spec::Crc32c`]) against the outlined kernels.
//! These specs need ISA flags, so unlike `specialize_tests.rs` they compile with them.

use cranelift::codegen::isa::CallConv;
use cranelift::codegen::settings;
use microlift::arch::x86_64::X86_64;
use microlift::backend::{ArtifactBackend, CraneliftBackend};
use microlift::core::{LiftedCode, LifterConfig, lift_to_code};
use microlift::testkit::prelude::*;
use microlift::testkit::rng::Rng;

struct Case {
    name: String,
    bytes: Vec<u8>,
    spec: Spec,
}

fn cases() -> Vec<Case> {
    let mut out = Vec::new();
    let mut push = |name: &str, bytes: &[u8], spec: Spec| {
        let mut bytes = bytes.to_vec();
        bytes.push(0xC3); // ret
        out.push(Case {
            name: name.to_string(),
            bytes,
            spec,
        });
    };

    let aes = Spec::Aes;
    push("aesenc", &[0x66, 0x0F, 0x38, 0xDC, 0xC1], aes);
    push("aesenclast", &[0x66, 0x0F, 0x38, 0xDD, 0xC1], aes);
    push("aesdec", &[0x66, 0x0F, 0x38, 0xDE, 0xC1], aes);
    push("aesdeclast", &[0x66, 0x0F, 0x38, 0xDF, 0xC1], aes);
    push("aesimc", &[0x66, 0x0F, 0x38, 0xDB, 0xC1], aes);
    push("aesenc-self", &[0x66, 0x0F, 0x38, 0xDC, 0xC0], aes);
    push("aesenc-m128", &[0x66, 0x0F, 0x38, 0xDC, 0x04, 0x24], aes);
    push("aesimc-m128", &[0x66, 0x0F, 0x38, 0xDB, 0x04, 0x24], aes);
    // The shapes aarch64 folds: an XOR, then rounds feeding rounds.
    for (name, round, last) in [("encrypt-chain", 0xDC, 0xDD), ("decrypt-chain", 0xDE, 0xDF)] {
        push(
            name,
            &[
                0x66, 0x0F, 0xEF, 0xC1, // pxor xmm0, xmm1
                0x66, 0x0F, 0x38, round, 0xC2, // round xmm0, xmm2
                0x66, 0x0F, 0x38, round, 0xC3, // round xmm0, xmm3
                0x66, 0x0F, 0x38, last, 0xC1, // last xmm0, xmm1
            ],
            aes,
        );
    }
    // A round still read after the next one: the fold must not drop it.
    push(
        "aesenc-shared",
        &[
            0x66, 0x0F, 0x38, 0xDC, 0xC1, // aesenc xmm0, xmm1
            0x66, 0x0F, 0x6F, 0xD8, // movdqa xmm3, xmm0
            0x66, 0x0F, 0x38, 0xDC, 0xC2, // aesenc xmm0, xmm2
        ],
        aes,
    );

    for imm in [0x00u8, 0x01, 0x10, 0x11, 0xEE, 0xFF] {
        push(
            &format!("pclmulqdq-{imm:02x}"),
            &[0x66, 0x0F, 0x3A, 0x44, 0xC1, imm],
            Spec::CarrylessMultiply,
        );
    }
    push(
        "pclmulqdq-m128",
        &[0x66, 0x0F, 0x3A, 0x44, 0x04, 0x24, 0x11],
        Spec::CarrylessMultiply,
    );

    let crc = Spec::Crc32c;
    push("crc32-r32-r8", &[0xF2, 0x0F, 0x38, 0xF0, 0xC1], crc);
    push("crc32-r32-r8-high", &[0xF2, 0x0F, 0x38, 0xF0, 0xC5], crc); // crc32 eax, ch
    push("crc32-r32-r16", &[0x66, 0xF2, 0x0F, 0x38, 0xF1, 0xC1], crc);
    push("crc32-r32-r32", &[0xF2, 0x0F, 0x38, 0xF1, 0xC1], crc);
    push("crc32-r64-r8", &[0xF2, 0x48, 0x0F, 0x38, 0xF0, 0xC1], crc);
    push("crc32-r64-r64", &[0xF2, 0x48, 0x0F, 0x38, 0xF1, 0xC1], crc);
    push("crc32-r32-m32", &[0xF2, 0x0F, 0x38, 0xF1, 0x04, 0x24], crc);
    push(
        "crc32-r64-m64",
        &[0xF2, 0x48, 0x0F, 0x38, 0xF1, 0x04, 0x24],
        crc,
    );
    out
}

const SEEDS: u64 = 16;

fn seeded_state(seed: u64) -> RegisterContext {
    let mut rng = Rng::new(seed);
    let mut init = RegisterContext::default();
    for xmm in init.xmm.iter_mut() {
        xmm[0] = rng.next_u64();
        xmm[1] = rng.next_u64();
    }
    init.rax = rng.next_u64();
    init.rcx = rng.next_u64();
    init
}

fn run(
    case: &Case,
    init: RegisterContext,
    vector_xmm: bool,
    spec: Specialization,
) -> RegisterContext {
    LiftTest::new(&case.bytes)
        .ctx(init)
        .vector_xmm(vector_xmm)
        .specialize(spec)
        .run()
        .ctx
}

#[track_caller]
fn assert_same(case: &Case, seed: u64, what: &str, a: &RegisterContext, b: &RegisterContext) {
    let state = |c: &RegisterContext| (c.xmm, c.rax, c.rcx, c.cf, c.zf, c.sf, c.of);
    assert_eq!(
        state(a),
        state(b),
        "{}: {what} diverged (seed {seed})",
        case.name
    );
}

fn host_specialization() -> Specialization {
    let flags = settings::Flags::new(settings::builder());
    let isa = CraneliftBackend::native_isa(flags, &[]).expect("host ISA");
    Specialization::for_isa(&*isa)
}

fn lift(bytes: &[u8], vector_xmm: bool, specialization: Specialization) -> LiftedCode {
    let config = LifterConfig {
        use_vector_xmm: vector_xmm,
        specialization,
        ..Default::default()
    };
    lift_to_code::<X86_64>(bytes, 0x1000, config).expect("lift")
}

/// Run on this host, the opcodes give the outlined kernels' results bit for bit.
#[test]
fn native_instructions_match_the_portable_kernels() {
    let spec = host_specialization();
    for case in cases() {
        if !spec.allows(case.spec) {
            eprintln!(
                "{}: host cannot lower {}, skipped",
                case.name,
                case.spec.name()
            );
            continue;
        }
        let scalar_modes: &[bool] = if case.spec.requires_vector_xmm() {
            &[]
        } else {
            &[false]
        };
        for seed in 0..SEEDS {
            let init = seeded_state(seed);
            let portable = run(&case, init, true, Specialization::generic());
            let native = run(&case, init, true, spec);
            assert_same(&case, seed, "native vs portable", &portable, &native);
            for &vector in scalar_modes {
                let native = run(&case, init, vector, spec);
                assert_same(&case, seed, "scalar native vs portable", &portable, &native);
            }
        }
    }
}

/// Each guest instruction becomes its opcode: no outlined helper is left.
#[test]
fn the_specs_replace_every_helper() {
    for case in cases() {
        for target in [SpecTarget::X86_64, SpecTarget::Aarch64] {
            let spec = Specialization::for_target(target).with_features(IsaFeatures::all());
            assert!(
                lift(&case.bytes, true, spec).helpers.is_empty(),
                "{}: {} left an outlined helper",
                case.name,
                target.name()
            );
        }
    }
}

/// Without the feature the spec is inert, so an ISA that lacks it still compiles the lift.
#[test]
fn inert_without_the_isa_feature() {
    for case in cases() {
        let base = lift(&case.bytes, true, Specialization::generic());
        for target in [SpecTarget::X86_64, SpecTarget::Aarch64] {
            let code = lift(&case.bytes, true, Specialization::for_target(target));
            assert_eq!(
                code.func.display().to_string(),
                base.func.display().to_string(),
                "{}: {} changed the IR without its feature",
                case.name,
                target.name()
            );
        }
    }
}

/// With its flags on, each target lowers the opcodes.
#[test]
fn each_target_lowers_with_its_flags() {
    let targets: [(SpecTarget, &str, &[(&str, &str)]); 2] = [
        (
            SpecTarget::X86_64,
            "x86_64-unknown-linux-gnu",
            &[
                ("has_sse41", "true"),
                ("has_sse42", "true"),
                ("has_aes", "true"),
                ("has_pclmulqdq", "true"),
            ],
        ),
        (
            SpecTarget::Aarch64,
            "aarch64-unknown-linux-gnu",
            &[("has_aes", "true"), ("has_crc32", "true")],
        ),
    ];
    for case in cases() {
        for (target, triple, isa_settings) in targets {
            let spec = Specialization::for_target(target).with_features(IsaFeatures::all());
            let mut code = lift(&case.bytes, true, spec);
            // Exercise lowering, not the host ABI.
            code.func.signature.call_conv = CallConv::SystemV;
            ArtifactBackend::compile_lifted_to_object_with_map(
                code,
                Some(triple),
                None,
                isa_settings,
            )
            .unwrap_or_else(|e| panic!("{} failed to lower for {triple}: {e:?}", case.name));
        }
    }
}
