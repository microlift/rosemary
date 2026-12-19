#![cfg(feature = "testkit")]

use microlift::testkit::prelude::*;

#[test]
fn syscall_saves_pc_and_flags_before_the_callback() {
    unsafe extern "C" fn capture(ctx: *mut RegisterContext) {
        let ctx = unsafe { &mut *ctx };
        ctx.r8 = ctx.rcx;
        ctx.r9 = ctx.r11;
    }
    // STC; STD; SYSCALL; UD2
    let out = LiftTest::new(&[0xf9, 0xfd, 0x0f, 5, 0x0f, 0x0b])
        .at(0x1000)
        .reg(|ctx| ctx.callbacks.handle_syscall = capture)
        .run();
    assert_eq!(out.ctx.r8, 0x1004);
    assert_eq!(out.ctx.r9 & 0x403, 0x403);
}

#[test]
fn bridge_effects_require_representable_argument_and_return_registers() {
    use iced_x86::Register;
    use microlift::{
        arch::x86_64::abi::abi_bridge_effects, core::abi::CallAbi,
        function_traits::FunctionArgumentType::*,
    };
    let mut abi = CallAbi::sysv_amd64();
    abi.int_arg_regs[0] = Register::FS.into();
    assert!(abi_bridge_effects(&abi, &[None, UnsignedWord]).is_none());
    abi.fp_ret_reg = 16;
    assert!(abi_bridge_effects(&abi, &[DoublePrecisionFp]).is_none());
}

#[test]
fn spill_placement_can_use_the_last_offset_without_wrapping_the_next_one() {
    use microlift::{
        core::abi::{ArgLocation, CallAbi, StackArgs},
        function_traits::FunctionArgumentType::*,
    };
    let mut abi = CallAbi::sysv_amd64().with_stack_args(StackArgs {
        reserved_bytes: u32::MAX - 7,
        slot_bytes: 8,
    });
    abi.int_arg_regs.clear();
    assert_eq!(
        abi.place_args(&[None, UnsignedWord]).unwrap()[0].1,
        ArgLocation::Stack(u32::MAX - 7)
    );
    assert!(
        abi.place_args(&[None, UnsignedWord, UnsignedWord])
            .is_none()
    );
}

#[test]
fn an_empty_repeated_port_transfer_never_reaches_the_host() {
    for op in [0x6c, 0x6e] {
        let out = LiftTest::new(&[0x67, 0xf3, op, 0x0f, 0x0b])
            .reg(|c| c.rcx = 1u64 << 32)
            .run();
        assert_eq!(out.exit, ExitReason::Ud2);
    }
}

#[test]
fn system_register_moves_can_use_the_interpreter() {
    unsafe extern "C" fn simulate(ctx: *mut RegisterContext, count: u64) {
        let c = unsafe { &mut *ctx };
        c.rax = count;
        c.rip += count * 3;
    }
    // MOV RAX,CR0; MOV DR0,RAX; UD2
    let out = LiftTest::new(&[0x0f, 0x20, 0xc0, 0x0f, 0x23, 0xc0, 0x0f, 0x0b])
        .with_config(|c| c.interpreter_fallback = true)
        .reg(|c| c.callbacks.interpreter_fallback = simulate)
        .run();
    assert_eq!((out.exit, out.ctx.rax), (ExitReason::Ud2, 2));
}

#[test]
fn far_memory_transfers_are_not_near_calls_or_jumps() {
    use microlift::{
        arch::x86_64::X86_64,
        core::{LifterConfig, lift_to_code},
    };
    for modrm in [0x18, 0x28] {
        // CALL FAR [RAX], JMP FAR [RAX]
        let bytes = [0x48, 0xff, modrm];
        assert!(lift_to_code::<X86_64>(&bytes, 0x1000, LifterConfig::default()).is_err());
        let config = LifterConfig {
            interpreter_fallback: true,
            ..Default::default()
        };
        assert!(lift_to_code::<X86_64>(&bytes, 0x1000, config).is_ok());
    }
}

#[test]
fn iret_and_system_returns_end_the_interpreter_run() {
    use microlift::arch::{
        ControlFlowKind,
        x86_64::decode::{control_flow, decode_one},
    };
    for code in [&[0x48, 0xcf][..], &[0x48, 0x0f, 0x07], &[0x48, 0x0f, 0x35]] {
        assert_eq!(
            control_flow(&decode_one(code, 0).unwrap()).kind,
            ControlFlowKind::Ret
        );
    }
}

#[test]
fn transactional_begin_and_abort_are_control_transfers() {
    use microlift::arch::{
        ControlFlowKind,
        x86_64::decode::{control_flow, decode_one},
    };
    let begin = control_flow(&decode_one(&[0xc7, 0xf8, 8, 0, 0, 0], 0x1000).unwrap());
    assert_eq!(
        (begin.kind, begin.static_targets),
        (ControlFlowKind::CondBranch, vec![0x100e])
    );
    let abort = control_flow(&decode_one(&[0xc6, 0xf8, 1], 0x2000).unwrap());
    assert_eq!(abort.kind, ControlFlowKind::IndirectBranch);
}

#[test]
fn multiply_effects_kill_the_previous_zero_and_sign_flags() {
    use microlift::arch::x86_64::decode::{decode_one, instruction_effects};
    let effects = instruction_effects(&decode_one(&[0x48, 0xf7, 0xe3], 0).unwrap()); // mul rbx
    for flag in ["cf", "of", "zf", "sf", "af", "pf"] {
        assert!(effects.writes.iter().any(|name| name == flag), "{flag}");
    }
}

#[test]
fn fcom_and_stac_report_their_status_register_outputs() {
    use microlift::arch::x86_64::decode::{decode_one, instruction_effects};
    let cmp = instruction_effects(&decode_one(&[0xd8, 0xd1], 0).unwrap()); // fcom st(1)
    for flag in ["c0", "c1", "c2", "c3"] {
        assert!(cmp.writes.iter().any(|name| name == flag), "{flag}");
    }
    let stac = instruction_effects(&decode_one(&[0x0f, 0x01, 0xcb], 0).unwrap());
    assert!(stac.writes.iter().any(|name| name == "ac"));
}

#[test]
fn address_overridden_movsd_uses_the_string_counter() {
    // With ECX zero there are no memory accesses.
    let out = LiftTest::new(&[0x67, 0xf3, 0xa5, 0x0f, 0x0b])
        .reg(|c| c.rcx = 1u64 << 32)
        .run();
    assert_eq!(out.exit, ExitReason::Ud2);
}

#[test]
fn explicit_undefined_opcodes_have_no_fallthrough() {
    use microlift::arch::{
        ControlFlowKind,
        x86_64::decode::{control_flow, decode_one},
    };
    for bytes in [&[0x0f, 0x0b][..], &[0x0f, 0xb9, 0xc0], &[0x0f, 0xff, 0xc0]] {
        assert_eq!(
            control_flow(&decode_one(bytes, 0).unwrap()).kind,
            ControlFlowKind::Invalid
        );
    }
}

#[test]
fn system_and_virtual_machine_entry_end_interpreted_batches() {
    use microlift::arch::{
        ControlFlowKind,
        x86_64::decode::{control_flow, decode_one},
    };
    for bytes in [&[0x0f, 0x34][..], &[0x0f, 0x01, 0xc2], &[0x0f, 0x01, 0xd8]] {
        assert_eq!(
            control_flow(&decode_one(bytes, 0).unwrap()).kind,
            ControlFlowKind::Call {
                static_target: None
            }
        );
    }
}

#[test]
fn ip_relative_memory_and_lea_depend_on_the_instruction_pointer() {
    use microlift::arch::x86_64::decode::{decode_one, instruction_effects};
    for (code, reg) in [
        (&[0x48, 0x8b, 5, 0, 0, 0, 0][..], "rip"),
        (&[0x67, 0x48, 0x8d, 5, 0, 0, 0, 0][..], "eip"),
    ] {
        let effects = instruction_effects(&decode_one(code, 0x1000).unwrap());
        assert!(effects.reads.iter().any(|name| name == reg));
    }
    let nop = decode_one(&[0x0f, 0x1f, 5, 0, 0, 0, 0], 0).unwrap();
    assert!(instruction_effects(&nop).reads.is_empty());
}

#[test]
fn segment_base_writes_feed_segmented_memory_reads() {
    use microlift::arch::x86_64::decode::{decode_one, instruction_effects};
    let effects = |bytes: &[u8]| instruction_effects(&decode_one(bytes, 0).unwrap());
    for (prefix, modrm, base) in [(0x64, 0xd0, "fs_base"), (0x65, 0xd8, "gs_base")] {
        assert!(
            effects(&[0xf3, 0x48, 0x0f, 0xae, modrm])
                .writes
                .iter()
                .any(|n| n == base)
        );
        assert!(
            effects(&[prefix, 0x48, 0x8b, 3])
                .reads
                .iter()
                .any(|n| n == base)
        );
        assert!(
            !effects(&[prefix, 0x48, 0x8d, 3])
                .reads
                .iter()
                .any(|n| n == base)
        );
    }
}

#[test]
fn interpreted_system_moves_do_not_advertise_transparent_flag_effects() {
    use microlift::arch::x86_64::{decode::decode_one, flag_effects::flag_effects};
    for code in [[0x0f, 0x20, 0xc0], [0x0f, 0x23, 0xc0]] {
        assert!(flag_effects(&decode_one(&code, 0).unwrap()).is_none());
    }
}

#[test]
fn far_return_restores_the_popped_code_selector() {
    let mut frame = [0u64, 0x1234_0033];
    let out = LiftTest::new(&[0x48, 0xcb]).no_unicorn()
        .reg(|ctx| { ctx.rsp = frame.as_mut_ptr() as u64; ctx.cs = 0x23; }).run();
    assert_eq!(out.ctx.cs, 0x33);
}

#[test]
fn zero_trip_addr32_rep_strings_publish_the_zero_extended_count() {
    let src = 0x1234_5678_0000_5678;
    let dst = 0x4321_8765_0000_8765;
    for (opcode, expected_src, expected_dst) in [
        (0xa4, 0x5678, 0x8765), // MOVSB
        (0xaa, src, 0x8765),    // STOSB
        (0xac, src, dst),       // LODSB
    ] {
        let out = LiftTest::new(&[0x67, 0xf3, opcode, 0x0f, 0x0b])
            .no_unicorn()
            .reg(|ctx| {
                ctx.rcx = 0xaaaa_3333_0000_0000;
                ctx.rsi = src;
                ctx.rdi = dst;
            })
            .run();
        assert_eq!((out.ctx.rcx, out.ctx.rsi, out.ctx.rdi), (0, expected_src, expected_dst));
    }
}
