use crate::cache::{Translation, enter};
use microlift::arch::x86_64::{X86_64, context::RegisterContext};
use microlift::core::{LiftedCode, LifterConfig, exit::ExitReason, lift_to_code};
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
        // The guest's fence orders it.
        assert!(has(Opcode::Load, 0));
        assert!(has(Opcode::StoreOrdered, 6));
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
fn native_crypto_matches_software() {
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
    let specialization = crate::program::lifter_config_base().specialization;
    let native = LifterConfig {
        specialization,
        ..config()
    };
    let native = super::lift_region(&bytes, IP, native).unwrap();
    use std::arch::is_aarch64_feature_detected as has;
    if super::opt_level().host_specific() && has!("aes") && has!("crc") {
        assert!(native.helpers.is_empty());
    }
    let portable = lift_to_code::<X86_64>(&bytes, IP, config()).unwrap();
    assert_eq!(execute(native), execute(portable));
}

/// The guest memory accesses and fences of `code`'s first function, in layout order.
fn memory_operations(code: &LiftedCode) -> Vec<Opcode> {
    let f = &code.func;
    f.layout
        .blocks()
        .flat_map(|block| f.layout.block_insts(block))
        .filter(|&i| {
            let data = &f.dfg.insts[i];
            data.opcode() == Opcode::Fence
                || data.alias_region(&f.dfg).is_some_and(|r| {
                    f.dfg.alias_regions[r].user_id == microlift::core::alias::GUEST_MEMORY_ID
                })
        })
        .map(|i| f.dfg.insts[i].opcode())
        .collect()
}

#[test]
fn a_pop_takes_the_value_just_pushed() {
    let bytes = [0x50, 0x5a, 0x48, 0xff, 0xc9, 0x75, 0xf9, 0xcc]; // push rax; pop rdx; dec rcx; jnz; int3
    let code = super::lift_region(&bytes, IP, config()).unwrap();
    if super::opt_level().host_specific() {
        assert_eq!(memory_operations(&code), [Opcode::StoreOrdered]);
    }
    let tr = Translation::compile(code, IP).unwrap();
    let mut stack = [0u64; 2];
    let mut ctx = RegisterContext::new();
    ctx.rsp = stack.as_mut_ptr_range().end as u64;
    ctx.rax = 0x1234;
    ctx.rcx = 3;
    run(&tr, &mut ctx);
    assert_eq!((ctx.rdx, stack), (0x1234, [0, 0x1234]));
}

#[test]
fn a_loop_counting_in_memory_keeps_ordinary_accesses() {
    // add dword [rsp],1; dec rcx; jnz; int3
    let bytes = [0x83, 0x04, 0x24, 0x01, 0x48, 0xff, 0xc9, 0x75, 0xf7, 0xcc];
    let code = super::lift_region(&bytes, IP, config()).unwrap();
    let operations = memory_operations(&code);
    assert!(operations.contains(&Opcode::Load) && operations.contains(&Opcode::Store));
    // add dword [rsp],1; add rsp,4; dec rcx; jnz; int3: another counter every time.
    let bytes = [
        0x83, 0x04, 0x24, 0x01, 0x48, 0x83, 0xc4, 0x04, 0x48, 0xff, 0xc9, 0x75, 0xf3, 0xcc,
    ];
    let code = super::lift_region(&bytes, IP, config()).unwrap();
    if super::opt_level().host_specific() {
        assert_eq!(
            memory_operations(&code),
            [Opcode::Fence, Opcode::LoadOrdered, Opcode::StoreOrdered]
        );
    }
}

#[test]
fn straight_line_accesses_need_no_barrier_between_them() {
    // mov rax,[rsi]; mov [rdi],rax; mov eax,[rsi+8]; movsd xmm0,[rsi+16]; movsd [rdi+16],xmm0; int3
    let bytes = [
        0x48, 0x8b, 0x06, 0x48, 0x89, 0x07, 0x8b, 0x46, 0x08, 0xf2, 0x0f, 0x10, 0x46, 0x10, 0xf2,
        0x0f, 0x11, 0x47, 0x10, 0xcc,
    ];
    let code = super::lift_region(&bytes, IP, config()).unwrap();
    if super::opt_level().host_specific() {
        // Without pinned links nothing says what the host left pending.
        let operations = memory_operations(&code);
        assert_eq!(operations[0], Opcode::Fence);
        assert!(!operations[1..].contains(&Opcode::Fence));
    }
    let tr = Translation::compile(code, IP).unwrap();
    let input: [u8; 40] = std::array::from_fn(|n| n as u8);
    for offset in 0..16 {
        let mut output = [0u8; 40];
        let mut ctx = RegisterContext::new();
        ctx.rsi = input[offset..].as_ptr() as u64;
        ctx.rdi = output[offset..].as_mut_ptr() as u64;
        run(&tr, &mut ctx);
        assert_eq!(output[offset..offset + 8], input[offset..offset + 8]);
        assert_eq!(
            output[offset + 16..offset + 24],
            input[offset + 16..offset + 24]
        );
    }
}

/// Lift `bytes`, a loop or a block that ends at a breakpoint, and list what orders it.
fn ordered(bytes: &[u8]) -> Vec<Opcode> {
    memory_operations(&super::lift_region(bytes, IP, config()).unwrap())
}

#[test]
fn loops_that_only_load_keep_barriers_where_an_acquire_costs_more() {
    if !super::opt_level().host_specific() {
        return;
    }
    // mov rax,[rax]; dec rcx; jnz; int3
    let chase = ordered(&[0x48, 0x8b, 0x00, 0x48, 0xff, 0xc9, 0x75, 0xf8, 0xcc]);
    assert!(!chase.contains(&Opcode::LoadOrdered), "{chase:?}");
    // movups xmm0,[rsi]; add rsi,16; dec rcx; jnz; int3
    let vector = ordered(&[
        0x0f, 0x10, 0x06, 0x48, 0x83, 0xc6, 0x10, 0x48, 0xff, 0xc9, 0x75, 0xf4, 0xcc,
    ]);
    assert!(!vector.contains(&Opcode::LoadOrdered), "{vector:?}");
    // mov rax,[rsi]; mov rdx,[rdi]; add rsi,8; add rdi,8; dec rcx; jnz; int3
    let streams = ordered(&[
        0x48, 0x8b, 0x06, 0x48, 0x8b, 0x17, 0x48, 0x83, 0xc6, 0x08, 0x48, 0x83, 0xc7, 0x08, 0x48,
        0xff, 0xc9, 0x75, 0xed, 0xcc,
    ]);
    assert!(!streams.contains(&Opcode::Load), "{streams:?}");
}

#[test]
fn a_locked_instruction_orders_the_load_before_it() {
    if !super::opt_level().host_specific() {
        return;
    }
    // mov rax,[rsi]; again: lock cmpxchg [rsi],rdx; jnz again; int3
    let bytes = [
        0x48, 0x8b, 0x06, 0xf0, 0x48, 0x0f, 0xb1, 0x16, 0x75, 0xf9, 0xcc,
    ];
    let operations = ordered(&bytes);
    assert_eq!(operations[..2], [Opcode::Fence, Opcode::Load]);
    assert!(!operations[1..].contains(&Opcode::Fence), "{operations:?}");
}

#[test]
fn a_vector_store_stays_whole_behind_a_barrier() {
    if !super::opt_level().host_specific() {
        return;
    }
    // movups xmm0,[rsi]; movups [rdi],xmm0; mov rax,[rdx]; int3
    let operations = ordered(&[0x0f, 0x10, 0x06, 0x0f, 0x11, 0x07, 0x48, 0x8b, 0x02, 0xcc]);
    use Opcode::{Fence, Load, Store};
    // The host takes over at the breakpoint, where nothing is assumed of the last load.
    assert_eq!(operations, [Fence, Load, Fence, Store, Load]);
}
