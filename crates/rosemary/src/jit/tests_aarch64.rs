use crate::cache::{Translation, enter};
use microlift::arch::x86_64::{X86_64, context::RegisterContext};
use microlift::core::{LifterConfig, exit::ExitReason, lift_to_code};
use microlift::cranelift_codegen::ir::Opcode;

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
fn loop_copies_aligned_and_unaligned_words_across_an_explicit_fence() {
    let bytes = [
        0x48, 0x8b, 0x06, // mov rax,[rsi]
        0x0f, 0xae, 0xf0, // mfence
        0x48, 0x89, 0x07, // mov [rdi],rax
        0x48, 0xff, 0xc9, 0x75, 0xf2, 0xcc, // dec rcx; jnz; int3
    ];
    let code = super::lift_region(&bytes, IP, config()).unwrap();
    let f = &code.func;
    let has = |op, offset| {
        f.layout.blocks().any(|b| {
            f.layout.block_insts(b).any(|i| {
                f.dfg.insts[i].opcode() == op
                    && code.source_map.decode(f.srcloc(i)) == Some(IP + offset)
            })
        })
    };
    assert!(has(Opcode::Fence, 3));
    if super::opt_level().host_specific() {
        assert!(has(Opcode::AtomicLoad, 0));
        assert!(has(Opcode::AtomicStore, 6));
    }
    let tr = Translation::compile(code, IP).unwrap();
    let input: [u8; 16] = std::array::from_fn(|n| n as u8);
    for offset in 0..8 {
        let mut output = [0xff; 16];
        let mut expected = output;
        expected[offset..offset + 8].copy_from_slice(&input[offset..offset + 8]);
        let mut ctx = RegisterContext::new();
        ctx.rsi = input[offset..].as_ptr() as u64;
        ctx.rdi = output[offset..].as_mut_ptr() as u64;
        ctx.rcx = 2;
        run(&tr, &mut ctx);
        assert_eq!(output, expected);
    }
}

#[test]
fn a_vector_move_stays_one_guest_access() {
    let bytes = [
        0xf3, 0x0f, 0x6f, 0x06, // movdqu xmm0,[rsi]
        0xf3, 0x0f, 0x7f, 0x07, // movdqu [rdi],xmm0
        0x48, 0xff, 0xc9, 0x75, 0xf3, 0xcc, // dec rcx; jnz; int3
    ];
    let code = super::lift_region(&bytes, IP, config()).unwrap();
    let f = &code.func;
    let mut accesses = Vec::new();
    for i in f
        .layout
        .blocks()
        .flat_map(|block| f.layout.block_insts(block))
    {
        let data = &f.dfg.insts[i];
        if data.alias_region(&f.dfg).is_some_and(|r| {
            f.dfg.alias_regions[r].user_id == microlift::core::alias::GUEST_MEMORY_ID
        }) {
            let value = match data.opcode() {
                Opcode::Load => f.dfg.first_result(i),
                Opcode::Store => f.dfg.inst_args(i)[0],
                // Exclusives fault on non-cacheable guest memory.
                op => panic!("unexpected guest access {op:?}"),
            };
            assert_eq!(f.dfg.value_type(value).bytes(), 16);
            accesses.push(data.opcode());
        }
    }
    // An aligned store can have its own branch.
    assert!(matches!(
        accesses.as_slice(),
        [Opcode::Load, Opcode::Store] | [Opcode::Load, Opcode::Store, Opcode::Store]
    ));
    let tr = Translation::compile(code, IP).unwrap();
    let input = core::array::from_fn::<_, 32, _>(|i| i as u8);
    for offset in 0..16 {
        let mut output = [0xffu8; 32];
        let mut expected = output;
        let src = &input[15 - offset..31 - offset];
        expected[offset..offset + 16].copy_from_slice(src);
        let mut ctx = RegisterContext::new();
        ctx.rsi = src.as_ptr() as u64;
        ctx.rdi = output[offset..].as_mut_ptr() as u64;
        ctx.rcx = 2;
        run(&tr, &mut ctx);
        assert_eq!(output, expected);
        assert_eq!(
            ctx.xmm[0],
            [
                u64::from_le_bytes(src[..8].try_into().unwrap()),
                u64::from_le_bytes(src[8..].try_into().unwrap())
            ]
        );
    }
}

#[test]
fn forward_rep_movsb_observes_overlapping_writes() {
    let code = super::lift_region(&[0xf3, 0xa4, 0xcc], IP, config()).unwrap();
    let tr = Translation::compile(code, IP).unwrap();
    let mut data = [0u8; 68];
    data[0] = 1;
    let mut ctx = RegisterContext::new();
    ctx.rsi = data.as_mut_ptr() as u64;
    ctx.rdi = ctx.rsi + 1;
    ctx.rcx = (data.len() - 1) as u64;
    run(&tr, &mut ctx);
    assert_eq!(data, [1; 68]);
    assert_eq!(ctx.rcx, 0);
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

#[test]
fn a_push_pop_pair_keeps_ordinary_memory_accesses() {
    let bytes = [0x50, 0x5a, 0x48, 0xff, 0xc9, 0x75, 0xf9, 0xcc]; // push rax; pop rdx; dec rcx; jnz; int3
    let code = super::lift_region(&bytes, IP, config()).unwrap();
    let f = &code.func;
    assert!(
        !f.layout
            .blocks()
            .flat_map(|b| f.layout.block_insts(b))
            .any(|i| {
                matches!(
                    f.dfg.insts[i].opcode(),
                    Opcode::AtomicLoad | Opcode::AtomicStore
                )
            })
    );
}
