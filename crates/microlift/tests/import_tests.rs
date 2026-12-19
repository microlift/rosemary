//! Import interception: fast-call (inline `call_indirect`, one `Return` exit) vs slow import (`ImportedFunctionCall` exit, host services and resumes).
//! Both call a host `strlen` from the same `call 0x2000` byte sequence; only `LifterConfig` differs.

use cranelift::prelude::*;
use cranelift_codegen::ir::{Function, UserFuncName};
use microlift::backend::CraneliftBackend;
use microlift::context::{ExitReason, RegisterContext};
use microlift::core::LiftedCode;
use microlift::core::abi::CallAbi;
use microlift::function_traits::{DynamicSymbol, trampoline_func};
use microlift::lifter::{ExecutionMode, Lifter, LifterConfig};
use microlift::os::get_host_calling_conv;

unsafe extern "C" fn host_strlen(s: *const u8) -> u64 {
    let mut n = 0u64;
    while unsafe { *s.add(n as usize) } != 0 {
        n += 1;
    }
    n
}

const LIFT_BASE: u64 = 0x1000;
const IMPORT_VA: u64 = 0x2000;
const EXIT_TRAMPOLINE: u64 = 0xFFFF_FFFF_FFFF_FFFF;

/// `mov rdi, <ptr> ; call 0x2000 ; ret`.
fn strlen_call_bytes(string_ptr: u64) -> Vec<u8> {
    let mut b = Vec::new();

    b.push(0x48);
    b.push(0xBF);
    b.extend_from_slice(&string_ptr.to_le_bytes());

    let next_ip = LIFT_BASE + 10 + 5;
    let rel32 = (IMPORT_VA as i64 - next_ip as i64) as i32;
    b.push(0xE8);
    b.extend_from_slice(&rel32.to_le_bytes());

    b.push(0xC3);

    b
}

fn lift_and_compile(bytes: &[u8], mut config: LifterConfig) -> (CraneliftBackend, *const u8) {
    // Sentinel declared here, not in each caller's config.
    config.exit_trampoline_address = Some(EXIT_TRAMPOLINE);

    let mut func = Function::with_name_signature(
        UserFuncName::user(0, 0),
        Signature::new(get_host_calling_conv()),
    );
    func.signature.params.push(AbiParam::new(types::I64));

    let mut func_ctx = cranelift_frontend::FunctionBuilderContext::new();
    let builder = cranelift_frontend::FunctionBuilder::new(&mut func, &mut func_ctx);
    let mut lifter = Lifter::with_config(builder, config);

    lifter.lift(bytes, LIFT_BASE).expect("lifting failed");
    let imports = lifter.aot_imports().to_vec();
    drop(lifter); // finalises the FunctionBuilder, releasing &mut func

    let mut backend = CraneliftBackend::new().expect("backend init failed");
    let code_ptr = backend
        .compile_lifted(LiftedCode::from_function_with_imports(func, imports))
        .expect("compilation failed");
    (backend, code_ptr)
}

fn make_ctx_and_stack() -> (RegisterContext, Vec<u64>) {
    let mut stack = vec![0u64; 64];
    let rsp = stack.as_mut_ptr() as u64 + (stack.len() as u64) * 8 - 8;
    unsafe { *(rsp as *mut u64) = EXIT_TRAMPOLINE };

    let mut ctx = RegisterContext::default();
    ctx.rsp = rsp;
    ctx.image_base = LIFT_BASE;
    ctx.rip = LIFT_BASE; // start of the lifted region

    (ctx, stack)
}

/// Fast-call: full `DynamicSymbol` metadata, so the import is an inline `call_indirect` with no VM exit.
#[test]
fn test_import_fast_call_strlen() {
    let test_string = b"hello, world!\0"; // strlen == 13
    let string_ptr = test_string.as_ptr() as u64;
    let bytes = strlen_call_bytes(string_ptr);

    let mut config = LifterConfig::default();
    config.register_fast_import(
        IMPORT_VA,
        DynamicSymbol::new("host_strlen", trampoline_func!(host_strlen, _)),
        CallAbi::sysv_amd64(),
    );

    let (_backend, code_ptr) = lift_and_compile(&bytes, config);
    let (mut ctx, _stack) = make_ctx_and_stack();

    let f: fn(*mut RegisterContext) = unsafe { std::mem::transmute(code_ptr) };
    f(&mut ctx);

    assert_eq!(
        ctx.exit_reason,
        ExitReason::Return as u32,
        "expected a clean Return exit; got {:?}",
        ctx.exit_reason
    );
    assert_eq!(ctx.rax, 13, "strlen(\"hello, world!\") should be 13");
}

/// Slow import: exits `ImportedFunctionCall` with `rip` at the `ret`; the host writes `rax` and re-enters.
#[test]
fn test_import_slow_call_strlen_with_resume() {
    let test_string = b"microlift\0"; // strlen == 9
    let string_ptr = test_string.as_ptr() as u64;
    let bytes = strlen_call_bytes(string_ptr);

    let mut config = LifterConfig::default();
    config.register_slow_import(IMPORT_VA);

    let (_backend, code_ptr) = lift_and_compile(&bytes, config);
    let (mut ctx, _stack) = make_ctx_and_stack();

    let f: fn(*mut RegisterContext) = unsafe { std::mem::transmute(code_ptr) };

    f(&mut ctx);

    assert_eq!(
        ctx.exit_reason,
        ExitReason::ImportedFunctionCall as u32,
        "expected ImportedFunctionCall on first run"
    );
    assert_eq!(
        ctx.imported_function_va, IMPORT_VA,
        "imported_function_va should identify the callee"
    );
    assert_eq!(
        ctx.rip,
        LIFT_BASE + 15,
        "rip should point to the instruction after the CALL (the ret)"
    );
    assert_eq!(
        ctx.rdi, string_ptr,
        "rdi should hold the string pointer arg"
    );

    let len = unsafe { host_strlen(ctx.rdi as *const u8) };
    ctx.rax = len; // write return value where the ABI says (RAX)

    f(&mut ctx);

    assert_eq!(
        ctx.exit_reason,
        ExitReason::Return as u32,
        "expected Return exit after resuming"
    );
    assert_eq!(ctx.rax, 9, "strlen(\"microlift\") should be 9");
}

/// A fast call is an `ExternalName::user(0, i)` relocation the JIT resolves.
#[test]
fn test_runtime_assisted_fast_call_strlen() {
    let test_string = b"hello, world!\0"; // strlen == 13
    let string_ptr = test_string.as_ptr() as u64;
    let bytes = strlen_call_bytes(string_ptr);

    let mut config = LifterConfig {
        execution_mode: ExecutionMode::RuntimeAssisted,
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        ..LifterConfig::default()
    };
    config.register_fast_import(
        IMPORT_VA,
        DynamicSymbol::new("host_strlen", trampoline_func!(host_strlen, _)),
        CallAbi::sysv_amd64(),
    );

    let mut func = Function::with_name_signature(
        UserFuncName::user(0, 0),
        Signature::new(get_host_calling_conv()),
    );
    func.signature.params.push(AbiParam::new(types::I64));

    let mut func_ctx = cranelift_frontend::FunctionBuilderContext::new();
    let builder = cranelift_frontend::FunctionBuilder::new(&mut func, &mut func_ctx);
    let mut lifter = Lifter::with_config(builder, config);
    lifter.lift(&bytes, LIFT_BASE).expect("lifting failed");

    let aot_imports: Vec<_> = lifter.aot_imports().to_vec();
    drop(lifter);

    let mut backend =
        CraneliftBackend::with_flags(settings::Flags::new(settings::builder()), &[]).unwrap();
    let code_ptr = backend
        .compile_lifted(LiftedCode::from_function_with_imports(func, aot_imports))
        .expect("JIT compilation with fast imports failed");

    let (mut ctx, _stack) = make_ctx_and_stack();
    let f: fn(*mut RegisterContext) = unsafe { std::mem::transmute(code_ptr) };
    f(&mut ctx);

    assert_eq!(
        ctx.exit_reason,
        ExitReason::Return as u32,
        "expected a clean Return exit (no ImportedFunctionCall); got {}",
        ctx.exit_reason,
    );
    assert_eq!(ctx.rax, 13, "strlen(\"hello, world!\") should be 13");
}

/// Two fast imports check the `ExternalName::user(0, i)` index assignment.
#[test]
fn test_runtime_assisted_fast_call_two_imports() {
    unsafe extern "C" fn host_strcmp(s1: *const u8, s2: *const u8) -> i64 {
        let mut i = 0usize;
        loop {
            let c1 = unsafe { *s1.add(i) };
            let c2 = unsafe { *s2.add(i) };
            if c1 != c2 {
                return (c1 as i64) - (c2 as i64);
            }
            if c1 == 0 {
                return 0;
            }
            i += 1;
        }
    }

    const STRCMP_VA: u64 = 0x3000;

    let s1 = b"abc\0";
    let s2 = b"abc\0";
    let p1 = s1.as_ptr() as u64;
    let p2 = s2.as_ptr() as u64;

    let mut bytes: Vec<u8> = Vec::new();
    let encode_call = |target: u64, next_ip: u64| -> Vec<u8> {
        let rel = (target as i64 - next_ip as i64) as i32;
        let mut v = vec![0xE8u8];
        v.extend_from_slice(&rel.to_le_bytes());
        v
    };
    let encode_mov_rdi = |val: u64| -> Vec<u8> {
        let mut v = vec![0x48u8, 0xBF];
        v.extend_from_slice(&val.to_le_bytes());
        v
    };
    let encode_mov_rsi = |val: u64| -> Vec<u8> {
        let mut v = vec![0x48u8, 0xBE];
        v.extend_from_slice(&val.to_le_bytes());
        v
    };

    let mov1 = encode_mov_rdi(p1); // 10 bytes
    let call1_next = LIFT_BASE + 10 + 5;
    let call1 = encode_call(IMPORT_VA, call1_next); // 5 bytes
    let mov2 = encode_mov_rdi(p1); // 10 bytes
    let mov3 = encode_mov_rsi(p2); // 10 bytes
    let call2_next = LIFT_BASE + 10 + 5 + 10 + 10 + 5;
    let call2 = encode_call(STRCMP_VA, call2_next); // 5 bytes

    bytes.extend_from_slice(&mov1);
    bytes.extend_from_slice(&call1);
    bytes.extend_from_slice(&mov2);
    bytes.extend_from_slice(&mov3);
    bytes.extend_from_slice(&call2);
    bytes.push(0xC3); // ret

    let mut config = LifterConfig {
        execution_mode: ExecutionMode::RuntimeAssisted,
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        ..LifterConfig::default()
    };
    config.register_fast_import(
        IMPORT_VA,
        DynamicSymbol::new("host_strlen", trampoline_func!(host_strlen, _)),
        CallAbi::sysv_amd64(),
    );
    config.register_fast_import(
        STRCMP_VA,
        DynamicSymbol::new(
            "host_strcmp",
            host_strcmp as unsafe extern "C" fn(*const u8, *const u8) -> i64,
        ),
        CallAbi::sysv_amd64(),
    );

    let mut func = Function::with_name_signature(
        UserFuncName::user(0, 0),
        Signature::new(get_host_calling_conv()),
    );
    func.signature.params.push(AbiParam::new(types::I64));

    let mut func_ctx = cranelift_frontend::FunctionBuilderContext::new();
    let builder = cranelift_frontend::FunctionBuilder::new(&mut func, &mut func_ctx);
    let mut lifter = Lifter::with_config(builder, config);
    lifter.lift(&bytes, LIFT_BASE).expect("lifting failed");

    let aot_imports: Vec<_> = lifter.aot_imports().to_vec();
    assert_eq!(aot_imports.len(), 2, "should have exactly 2 AOT imports");
    drop(lifter);

    let mut backend =
        CraneliftBackend::with_flags(settings::Flags::new(settings::builder()), &[]).unwrap();
    let code_ptr = backend
        .compile_lifted(LiftedCode::from_function_with_imports(func, aot_imports))
        .expect("JIT compilation with fast imports failed");

    let (mut ctx, _stack) = make_ctx_and_stack();
    let f: fn(*mut RegisterContext) = unsafe { std::mem::transmute(code_ptr) };
    f(&mut ctx);

    assert_eq!(
        ctx.exit_reason,
        ExitReason::Return as u32,
        "expected a clean Return; got {}",
        ctx.exit_reason
    );
    assert_eq!(ctx.rax as i64, 0, "strcmp(\"abc\", \"abc\") should be 0");
}

// The guest ABI belongs to the lifted code, not the host: same function under different `CallAbi`s.

fn call_bytes(target: u64, next_ip: u64) -> Vec<u8> {
    let mut b = vec![0xE8];
    b.extend_from_slice(&((target as i64 - next_ip as i64) as i32).to_le_bytes());
    b
}

/// Microsoft x64 guest: first integer argument in RCX.
#[test]
fn test_import_fast_call_win64_abi() {
    let test_string = b"hello, world!\0"; // strlen == 13
    let mut bytes = vec![0x48, 0xB9];
    bytes.extend_from_slice(&(test_string.as_ptr() as u64).to_le_bytes());
    bytes.extend_from_slice(&call_bytes(IMPORT_VA, LIFT_BASE + 10 + 5));
    bytes.push(0xC3);

    let mut config = LifterConfig::default();
    config.register_fast_import(
        IMPORT_VA,
        DynamicSymbol::new("host_strlen", trampoline_func!(host_strlen, _)),
        CallAbi::win64(),
    );

    let (_backend, code_ptr) = lift_and_compile(&bytes, config);
    let (mut ctx, _stack) = make_ctx_and_stack();
    let f: fn(*mut RegisterContext) = unsafe { std::mem::transmute(code_ptr) };
    f(&mut ctx);

    assert_eq!(ctx.exit_reason, ExitReason::Return as u32);
    assert_eq!(
        ctx.rax, 13,
        "win64 fast call must read its argument from RCX"
    );
}

/// Two imports with different conventions in one region (RDI for SysV, RCX for Win64).
#[test]
fn test_import_fast_calls_with_mixed_abis() {
    const WIN64_VA: u64 = 0x3000;
    let long_string = b"hello, world!\0"; // 13
    let short_string = b"abc\0"; // 3

    let mut bytes = vec![0x48, 0xBF];
    bytes.extend_from_slice(&(long_string.as_ptr() as u64).to_le_bytes());
    bytes.extend_from_slice(&call_bytes(IMPORT_VA, LIFT_BASE + 15));
    bytes.extend_from_slice(&[0x48, 0x89, 0xC3]);
    bytes.extend_from_slice(&[0x48, 0xB9]);
    bytes.extend_from_slice(&(short_string.as_ptr() as u64).to_le_bytes());
    bytes.extend_from_slice(&call_bytes(WIN64_VA, LIFT_BASE + 33));
    bytes.extend_from_slice(&[0x48, 0x01, 0xD8]);
    bytes.push(0xC3);

    let mut config = LifterConfig::default();
    config.register_fast_import(
        IMPORT_VA,
        DynamicSymbol::new("host_strlen", trampoline_func!(host_strlen, _)),
        CallAbi::sysv_amd64(),
    );
    config.register_fast_import(
        WIN64_VA,
        DynamicSymbol::new("host_strlen_win64", trampoline_func!(host_strlen, _)),
        CallAbi::win64(),
    );

    let (_backend, code_ptr) = lift_and_compile(&bytes, config);
    let (mut ctx, _stack) = make_ctx_and_stack();
    let f: fn(*mut RegisterContext) = unsafe { std::mem::transmute(code_ptr) };
    f(&mut ctx);

    assert_eq!(ctx.exit_reason, ExitReason::Return as u32);
    assert_eq!(ctx.rax, 13 + 3, "each import must use its own convention");
}

/// Stack-based convention (32-bit cdecl style): every argument pushed by the caller.
#[test]
fn test_import_fast_call_stack_passed_argument() {
    let test_string = b"hello, world!\0"; // strlen == 13

    let mut bytes = vec![0x48, 0xB8];
    bytes.extend_from_slice(&(test_string.as_ptr() as u64).to_le_bytes());
    bytes.push(0x50);
    bytes.extend_from_slice(&call_bytes(IMPORT_VA, LIFT_BASE + 16));
    bytes.extend_from_slice(&[0x48, 0x83, 0xC4, 0x08]);
    bytes.push(0xC3);

    let stack_abi = CallAbi {
        name: "all_stack",
        int_arg_regs: Vec::new(),
        fp_arg_regs: Vec::new(),
        ..CallAbi::sysv_amd64()
    };

    let mut config = LifterConfig::default();
    config.register_fast_import(
        IMPORT_VA,
        DynamicSymbol::new("host_strlen", trampoline_func!(host_strlen, _)),
        stack_abi,
    );

    let (_backend, code_ptr) = lift_and_compile(&bytes, config);
    let (mut ctx, _stack) = make_ctx_and_stack();
    let f: fn(*mut RegisterContext) = unsafe { std::mem::transmute(code_ptr) };
    f(&mut ctx);

    assert_eq!(ctx.exit_reason, ExitReason::Return as u32);
    assert_eq!(ctx.rax, 13, "argument must be read from the guest stack");
}

/// An ABI with no stack rule cannot place spilled arguments, so the import demotes to a VM exit.
#[test]
fn test_import_without_stack_rule_is_demoted() {
    let test_string = b"hello, world!\0";
    let bytes = strlen_call_bytes(test_string.as_ptr() as u64);

    let no_arg_regs = CallAbi {
        name: "registerless",
        int_arg_regs: Vec::new(),
        fp_arg_regs: Vec::new(),
        stack_args: None,
        ..CallAbi::sysv_amd64()
    };

    let mut config = LifterConfig::default();
    config.register_fast_import(
        IMPORT_VA,
        DynamicSymbol::new("host_strlen", trampoline_func!(host_strlen, _)),
        no_arg_regs,
    );

    let (_backend, code_ptr) = lift_and_compile(&bytes, config);
    let (mut ctx, _stack) = make_ctx_and_stack();
    let f: fn(*mut RegisterContext) = unsafe { std::mem::transmute(code_ptr) };
    f(&mut ctx);

    assert_eq!(
        ctx.exit_reason,
        ExitReason::ImportedFunctionCall as u32,
        "an unplaceable argument must fall back to the slow exit"
    );
    assert_eq!(ctx.imported_function_va, IMPORT_VA);
}

#[test]
fn segmented_rip_relative_call_reads_the_indirect_slot() {
    for segment in [0x64, 0x65] {
        let mut config = LifterConfig::default();
        config.register_slow_import(IMPORT_VA);
        let mut bytes = vec![segment, 0xff, 0x15]; // call fs/gs:[rip + disp32]
        bytes.extend_from_slice(&((IMPORT_VA - (LIFT_BASE + 7)) as i32).to_le_bytes());
        bytes.push(0xc3);
        let (_backend, code_ptr) = lift_and_compile(&bytes, config);
        let (mut ctx, _stack) = make_ctx_and_stack();
        let target = 0x3456_7890_u64;
        let segment_base = &target as *const u64 as u64 - IMPORT_VA;
        if segment == 0x64 {
            ctx.fs_base = segment_base;
        } else {
            ctx.gs_base = segment_base;
        }

        let f: fn(*mut RegisterContext) = unsafe { std::mem::transmute(code_ptr) };
        f(&mut ctx);
        assert_eq!(ctx.exit_reason, ExitReason::IndirectCall as u32);
        assert_eq!(ctx.imported_function_va, target);
    }
}

#[test]
fn fixed_address_eip_relative_imports_intercept_the_registered_slot() {
    use microlift::core::AddressMode;
    let bytes = [0x67, 0xff, 0x15, 0xf9, 0x0f, 0, 0, 0xc3]; // call [eip+0xff9]
    let mut config = LifterConfig {
        address_mode: AddressMode::Direct,
        ..Default::default()
    };
    config.register_slow_import(IMPORT_VA);
    let ir = microlift::core::lift_to_function::<microlift::arch::x86_64::X86_64>(
        &bytes, LIFT_BASE, config,
    )
    .unwrap()
    .display()
    .to_string();
    // The intercepted call does not load a callee address from guest memory.
    let mut ordinary = LifterConfig {
        address_mode: AddressMode::Direct,
        ..Default::default()
    };
    ordinary.register_slow_import(IMPORT_VA);
    let reference = microlift::core::lift_to_function::<microlift::arch::x86_64::X86_64>(
        &[0x2e, 0xff, 0x15, 0xf9, 0x0f, 0, 0, 0xc3],
        LIFT_BASE,
        ordinary,
    )
    .unwrap()
    .display()
    .to_string();
    assert_eq!(
        ir.matches("load.i64").count(),
        reference.matches("load.i64").count()
    );
}

#[test]
fn a_void_import_with_an_empty_signature_lifts() {
    let mut config = LifterConfig::default();
    let symbol = DynamicSymbol {
        name: "void_no_args",
        value: std::ptr::null_mut(),
        arg_types: vec![],
        is_ellipsis_function: false,
        has_execution_side_effects: false,
    };
    config.register_fast_import(IMPORT_VA, symbol, CallAbi::sysv_amd64());
    let bytes = call_bytes(IMPORT_VA, LIFT_BASE + 5);
    microlift::core::lift_to_function::<microlift::arch::x86_64::X86_64>(&bytes, LIFT_BASE, config)
        .unwrap();
}

#[test]
fn custom_fast_import_can_use_subregisters_for_arguments_and_results() {
    unsafe extern "C" fn increment(v: u32) -> u32 {
        v + 1
    }
    let mut abi = CallAbi::sysv_amd64();
    abi.int_arg_regs[0] = iced_x86::Register::EDI.into();
    abi.int_ret_reg = iced_x86::Register::EAX.into();
    let mut config = LifterConfig::default();
    config.register_fast_import(
        IMPORT_VA,
        DynamicSymbol::new("increment", trampoline_func!(increment, _)),
        abi,
    );
    let mut code = call_bytes(IMPORT_VA, LIFT_BASE + 5).to_vec();
    code.push(0xc3);
    let (_backend, entry) = lift_and_compile(&code, config);
    let (mut ctx, _stack) = make_ctx_and_stack();
    ctx.rdi = (1u64 << 32) | 41;
    ctx.rax = u64::MAX;
    let run: fn(*mut RegisterContext) = unsafe { std::mem::transmute(entry) };
    run(&mut ctx);
    assert_eq!(ctx.rax, 42);
}

#[test]
fn large_fast_import_stack_offsets_address_above_the_stack_pointer() {
    use microlift::core::abi::StackArgs;
    unsafe extern "C" fn identity(value: u64) -> u64 {
        value
    }
    let mut abi = CallAbi::sysv_amd64();
    abi.int_arg_regs.clear();
    let offset = 0x8000_0000u32;
    abi.stack_args = Some(StackArgs {
        reserved_bytes: offset,
        slot_bytes: 8,
    });
    let mut cfg = LifterConfig::default();
    cfg.register_fast_import(
        IMPORT_VA,
        DynamicSymbol::new("identity", trampoline_func!(identity, _)),
        abi,
    );
    let mut code = call_bytes(IMPORT_VA, LIFT_BASE + 5).to_vec();
    code.extend([0x0f, 0x0b]);
    let ir =
        microlift::core::lift_to_function::<microlift::arch::x86_64::X86_64>(&code, LIFT_BASE, cfg)
            .unwrap()
            .display()
            .to_string();
    // An i32::MIN displacement would load four GiB below the requested argument.
    assert!(
        !ir.contains("-2147483648") && !ir.contains("-0x8000_0000"),
        "{ir}"
    );
}

#[test]
fn slow_pointer_tail_thunk_exits_at_the_callers_return_address() {
    let code = [0xff, 0x25, 0xfa, 0x0f, 0, 0]; // jmp [rip+0xffa] at 0x1000
    for demoted in [false, true] {
        let mut config = LifterConfig::default();
        if demoted {
            let mut abi = CallAbi::sysv_amd64();
            abi.int_arg_regs.clear();
            abi.stack_args = None;
            config.register_fast_import(
                IMPORT_VA,
                DynamicSymbol::new("host_strlen", trampoline_func!(host_strlen, _)),
                abi,
            );
        } else {
            config.register_slow_import(IMPORT_VA);
        }
        let (_backend, code_ptr) = lift_and_compile(&code, config);
        let (mut ctx, mut stack) = make_ctx_and_stack();
        let slot = 0x3456_7890_u64;
        let runtime_slot = &slot as *const u64 as u64;
        ctx.image_base = runtime_slot - (IMPORT_VA - LIFT_BASE);
        ctx.rip = ctx.image_base;
        let before_rsp = ctx.rsp;
        let resume = 0x1234_5678;
        *stack.last_mut().unwrap() = resume;
        let run: unsafe extern "C" fn(*mut RegisterContext) =
            unsafe { std::mem::transmute(code_ptr) };
        unsafe { run(&mut ctx) };
        assert_eq!(ctx.exit_reason, ExitReason::ImportedFunctionCall as u32);
        assert_eq!(ctx.imported_function_va, runtime_slot);
        assert_eq!((ctx.rip, ctx.rsp), (resume, before_rsp + 8));
    }
}

#[test]
fn rip_relative_tail_thunk_uses_the_registered_pointer_slot() {
    use microlift::{arch::x86_64::X86_64, core::lift_to_code};
    let mut cfg = LifterConfig::default();
    cfg.register_fast_import(
        IMPORT_VA,
        DynamicSymbol::new("host_strlen", trampoline_func!(host_strlen, _)),
        CallAbi::sysv_amd64(),
    );
    let bytes = [0xff, 0x25, 0xfa, 0x0f, 0, 0]; // jmp [rip+0xffa] at 0x1000
    let lifted = lift_to_code::<X86_64>(&bytes, LIFT_BASE, cfg).unwrap();
    assert_eq!(lifted.imports.len(), 1);
    assert!(
        lifted
            .func
            .display()
            .to_string()
            .lines()
            .any(|line| line.contains("call fn"))
    );
}

#[test]
fn a_fast_import_cannot_pass_or_return_the_internal_xmm_scratch_slot() {
    use microlift::{arch::x86_64::X86_64, core::lift_to_code};
    unsafe extern "C" fn identity(v: f64) -> f64 {
        v
    }
    for bad_return in [false, true] {
        let mut abi = CallAbi::sysv_amd64();
        if bad_return {
            abi.fp_ret_reg = 16;
        } else {
            abi.fp_arg_regs[0] = 16;
        }
        let mut config = LifterConfig::default();
        config.register_fast_import(
            IMPORT_VA,
            DynamicSymbol::new("identity", trampoline_func!(identity, _)),
            abi,
        );
        let bytes = call_bytes(IMPORT_VA, LIFT_BASE + 5);
        assert!(lift_to_code::<X86_64>(&bytes, LIFT_BASE, config).is_err());
    }
}

#[cfg(all(
    any(target_arch = "aarch64", target_arch = "x86_64"),
    not(target_os = "windows")
))]
mod aggregates {
    use super::IMPORT_VA;
    use microlift::core::FastImport;
    use microlift::core::aggregate::{Aggregate, AggregateSignature, Shape, Shape::Scalar};
    use microlift::core::bridge::ImportKind;
    use microlift::core::symbol::ImportDecision;
    use microlift::function_traits::FunctionArgumentType::{
        self as T, DoublePrecisionFp as D, SinglePrecisionFp as F, UnsignedDoubleword as U,
    };
    use microlift::testkit::prelude::*;

    const CALL: &[u8] = &[0xe8, 0xfb, 0x0f, 0, 0, 0xc3];
    const TAIL: &[u8] = &[0xe9, 0xfb, 0x0f, 0, 0];

    fn structure(fields: &[T]) -> Shape {
        Shape::Struct(Aggregate::from_fields(fields))
    }

    fn import(address: *const (), shapes: &[Shape]) -> FastImport {
        FastImport::aggregate(
            "test",
            "native",
            address as usize,
            AggregateSignature::new(shapes).unwrap().into(),
        )
    }

    #[test]
    fn packs_and_unpacks_float_pairs_without_rounding() {
        #[repr(C)]
        struct Triple(f32, f32, f32);
        extern "C" fn rotate(t: Triple) -> Triple {
            Triple(t.1, t.2, t.0)
        }
        let ty = structure(&[F; 3]);
        for vector in [true, false] {
            let out = LiftTest::new(CALL)
                .no_unicorn()
                .vector_xmm(vector)
                .opt(Opt::Speed)
                .with_config(|c| {
                    c.register_fast(
                        IMPORT_VA,
                        import(rotate as *const (), &[ty.clone(), ty.clone()]),
                    )
                })
                .reg(|c| {
                    c.xmm[0][0] = 0x80000000_7fc12345;
                    c.xmm[1][0] = 0x3f800000;
                })
                .run();
            assert_eq!(out.exit, ExitReason::Return);
            assert_eq!(out.ctx.xmm[0], [0x3f800000_80000000, 0]);
            assert_eq!(out.ctx.xmm[1][0] as u32, 0x7fc12345);
        }
    }

    #[test]
    fn mixed_eightbytes_use_independent_register_banks() {
        #[repr(C)]
        struct Pair(f64, u64);
        extern "C" fn adjust(i: u64, p: Pair, d: f64) -> Pair {
            Pair(p.0 + d, p.1 + i)
        }
        let pair = structure(&[D, U]);
        let out = LiftTest::new(CALL)
            .no_unicorn()
            .with_config(|c| {
                c.register_fast(
                    IMPORT_VA,
                    import(
                        adjust as *const (),
                        &[pair.clone(), Scalar(U), pair, Scalar(D)],
                    ),
                )
            })
            .reg(|c| {
                c.rdi = 7;
                c.rsi = 11;
                c.xmm[0][0] = 2f64.to_bits();
                c.xmm[1][0] = 4f64.to_bits();
            })
            .run();
        assert_eq!(out.exit, ExitReason::Return);
        assert_eq!(out.ctx.rax, 18);
        assert_eq!(out.ctx.xmm[0][0], 6f64.to_bits());
    }

    #[test]
    fn tail_call_moves_stack_hfa_to_the_guest_result_buffer() {
        #[repr(C)]
        struct Rect([f64; 4]);
        extern "C" fn translate(mut rect: Rect, n: u64, delta: f64) -> Rect {
            rect.0[0] += n as f64;
            rect.0[3] -= delta;
            rect
        }
        let rect = structure(&[D; 4]);
        let mut stack = [
            0,
            1f64.to_bits(),
            2f64.to_bits(),
            3f64.to_bits(),
            4f64.to_bits(),
        ];
        let mut dest = [0f64; 4];
        let out = LiftTest::new(TAIL)
            .no_unicorn()
            .opt(Opt::Speed)
            .with_config(|c| {
                c.register_fast(
                    IMPORT_VA,
                    import(
                        translate as *const (),
                        &[rect.clone(), rect, Scalar(U), Scalar(D)],
                    ),
                )
            })
            .reg(|c| {
                c.rsp = stack.as_mut_ptr() as u64;
                c.rdi = dest.as_mut_ptr() as u64;
                c.rsi = 5;
                c.xmm[0][0] = 0.5f64.to_bits();
            })
            .run();
        assert_eq!(out.exit, ExitReason::Return);
        assert_eq!(out.ctx.rax, dest.as_ptr() as u64);
        assert_eq!(dest, [6., 2., 3., 3.5]);
    }

    #[test]
    fn indirect_argument_is_a_private_copy_and_sret_preserves_the_first_argument() {
        #[repr(C)]
        struct Large([u64; 3]);
        extern "C" fn change(mut x: Large, n: u64) -> Large {
            unsafe { std::ptr::write_volatile(&mut x.0[1], n) };
            x
        }
        let ty = structure(&[U; 3]);
        let mut stack = [0u64, 10, 20, 30];
        let mut dest = [0u64; 3];
        let out = LiftTest::new(TAIL)
            .no_unicorn()
            .opt(Opt::Speed)
            .with_config(|c| {
                c.register_fast(
                    IMPORT_VA,
                    import(change as *const (), &[ty.clone(), ty, Scalar(U)]),
                )
            })
            .reg(|c| {
                c.rsp = stack.as_mut_ptr() as u64;
                c.rdi = dest.as_mut_ptr() as u64;
                c.rsi = 42;
            })
            .run();
        assert_eq!(out.exit, ExitReason::Return);
        assert_eq!(out.ctx.rax, dest.as_ptr() as u64);
        assert_eq!(dest, [10, 42, 30]);
        assert_eq!(stack[2], 20);
    }

    #[test]
    fn spilled_pair_leaves_the_last_integer_register_for_the_next_argument() {
        #[repr(C)]
        struct Pair(u64, u64);
        extern "C" fn add(a: u64, b: u64, c: u64, d: u64, e: u64, x: Pair, f: u64) -> Pair {
            Pair(a + b + c + d + e + x.0, f + x.1)
        }
        let pair = structure(&[U; 2]);
        let mut shapes = vec![pair.clone()];
        shapes.extend([
            Scalar(U),
            Scalar(U),
            Scalar(U),
            Scalar(U),
            Scalar(U),
            pair,
            Scalar(U),
        ]);
        let mut stack = [0u64, 10, 20];
        let out = LiftTest::new(TAIL)
            .no_unicorn()
            .with_config(|c| c.register_fast(IMPORT_VA, import(add as *const (), &shapes)))
            .reg(|c| {
                c.rsp = stack.as_mut_ptr() as u64;
                c.rdi = 3;
                c.r9 = 4;
            })
            .run();
        assert_eq!(out.exit, ExitReason::Return);
        assert_eq!((out.ctx.rax, out.ctx.rdx), (13, 24));
    }

    #[test]
    fn cache_decisions_distinguish_layouts_with_the_same_host_signature() {
        let key = |ty| ImportDecision::of(Some(&ImportKind::Fast(import(std::ptr::null(), &[ty]))));
        assert_ne!(
            key(structure(&[U; 2])),
            key(structure(&[T::UnsignedWord; 4]))
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn a_partially_spilled_hfa_is_not_split_across_registers_and_stack() {
        let mut shapes = vec![Scalar(T::None)];
        shapes.extend(vec![Scalar(D);7]);
        shapes.push(structure(&[D;2]));
        assert!(AggregateSignature::new(&shapes).is_none());
    }

    #[test]
    fn malformed_and_variadic_shapes_are_rejected() {
        let mut bad = Aggregate::from_fields(&[U; 2]);
        bad.leaves[1].offset = 3;
        assert!(AggregateSignature::new(&[Shape::Struct(bad)]).is_none());
        assert!(AggregateSignature::new(&[structure(&[F; 2]), Scalar(T::VariadicList)]).is_none());
    }
}
