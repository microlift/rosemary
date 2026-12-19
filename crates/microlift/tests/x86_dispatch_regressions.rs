use iced_x86::{Decoder, DecoderOptions, Register};
use microlift::vsa::{RegisterValueSet, ValueSet, ValueSetAnalyzer, resolved_indirect_targets};

#[test]
fn a_bridge_register_must_hold_its_declared_integer_type() {
    use microlift::{
        arch::x86_64::abi::abi_bridge_effects, core::abi::CallAbi,
        function_traits::FunctionArgumentType as F,
    };
    let mut abi = CallAbi::sysv_amd64();
    abi.int_arg_regs[0] = Register::AL.into();
    abi.int_ret_reg = Register::AX.into();
    assert!(abi_bridge_effects(&abi, &[F::None, F::Pointer]).is_none());
    assert!(abi_bridge_effects(&abi, &[F::UnsignedWord]).is_none());
    assert!(abi_bridge_effects(&abi, &[F::UnsignedHalfword, F::UnsignedByte]).is_some());
}

#[test]
fn xmm_masks_do_not_alias_out_of_range_indices() {
    use microlift::arch::x86_64::abi::xmm_mask;
    assert_eq!(xmm_mask(&[0, 15, 16, 31, 32, 255]), xmm_mask(&[0, 15]));
}

#[test]
fn vector_pin_lookup_rejects_scratch_and_wrapped_indices() {
    use cranelift::prelude::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_codegen::ir::Function;
    use microlift::{
        arch::x86_64::X86_64,
        core::{GuestArch, LifterConfig, pin::PinnedReg},
    };
    let mut func = Function::new();
    let mut context = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut func, &mut context);
    let state = X86_64::new_state(
        &mut builder,
        &LifterConfig {
            use_vector_xmm: true,
            ..Default::default()
        },
    );
    for idx in [16, 256] {
        assert!(X86_64::pinned_slot_var(&state, PinnedReg::vector(idx)).is_none());
    }
}

fn jump_targets(prefix: &[u8]) -> Option<Vec<u64>> {
    let mut bytes = prefix.to_vec();
    bytes.extend([0xff, 0xe0]); // jmp rax
    resolved_indirect_targets(&bytes, 0x1000, &[])
        .jumps
        .remove(&(0x1000 + prefix.len() as u64))
}

#[test]
fn system_entry_continuations_discard_stale_targets() {
    for system in [&[0x0f, 0x34][..], &[0x0f, 1, 0xc1]] {
        let mut code = vec![0xb8, 0x34, 0x12, 0, 0];
        code.extend(system);
        assert_eq!(jump_targets(&code), None);
    }
}

#[test]
fn function_call_abi_does_not_preserve_gprs_across_int80() {
    let mut pre = RegisterValueSet::new();
    pre.set(Register::RAX, ValueSet::Constant(1));
    let int = Decoder::new(64, &[0xcd, 0x80], DecoderOptions::NONE).decode();
    let post = ValueSetAnalyzer::new()
        .with_standard_abi()
        .transfer(&pre, &int);
    assert_eq!(post.get(Register::RAX), ValueSet::Top);
}
