use crate::cache::{Translation, enter};
use microlift::arch::x86_64::{X86_64, context::RegisterContext};
use microlift::core::{LifterConfig, exit::ExitReason, lift_to_code};

const IP: u64 = 0x1000;

fn config() -> LifterConfig {
    LifterConfig {
        use_vector_xmm: true,
        total_store_order: true,
        ..Default::default()
    }
}

fn run(tr: &Translation, ctx: &mut RegisterContext) {
    ctx.rip = IP;
    assert_eq!(
        darwin::call_as_darwin!(enter(tr, ctx)),
        ExitReason::Breakpoint
    );
}

#[test]
fn native_rounds_and_portable_helpers_match_software() {
    let bytes = [
        0x66, 0x0f, 0x38, 0xdb, 0xc1, // aesimc xmm0,xmm1
        0x66, 0x0f, 0x38, 0xde, 0xc2, // aesdec xmm0,xmm2
        0x66, 0x0f, 0x38, 0xdf, 0xc2, // aesdeclast xmm0,xmm2
        0x66, 0x0f, 0x38, 0xdc, 0xca, // aesenc xmm1,xmm2
        0x66, 0x0f, 0x38, 0xdd, 0xca, // aesenclast xmm1,xmm2
        0x66, 0x0f, 0x3a, 0x44, 0xd1, 0x01, // pclmulqdq xmm2,xmm1,1
        0xf2, 0x0f, 0x38, 0xf0, 0xc1, // crc32 eax,cl
        0x66, 0xf2, 0x0f, 0x38, 0xf1, 0xc1, // crc32 eax,cx
        0xf2, 0x0f, 0x38, 0xf1, 0xc1, // crc32 eax,ecx
        0xf2, 0x48, 0x0f, 0x38, 0xf1, 0xc1, // crc32 rax,rcx
        0xcc,
    ];
    let execute = |code| {
        let tr = Translation::compile(code, IP).unwrap();
        let mut ctx = RegisterContext::new();
        ctx.xmm[1] = [0x123456789abcdef0, 0xfedcba9876543210];
        ctx.xmm[2] = [0xabcdef, 0xdeadbeef];
        ctx.rax = u64::MAX;
        ctx.rcx = 0xfedcba9876543210;
        run(&tr, &mut ctx);
        (ctx.rax, ctx.xmm.0)
    };
    let native = super::lift_region(&bytes, IP, config()).unwrap();
    if super::opt_level().host_specific() && !super::crypto::imports().is_empty() {
        assert!(!native.imports.is_empty());
        assert!(!native.helpers.is_empty());
    }
    let portable = lift_to_code::<X86_64>(&bytes, IP, config()).unwrap();
    assert_eq!(execute(native), execute(portable));
}
