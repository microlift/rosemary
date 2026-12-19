//! Direct entries: a region split into one function per entry, and what a link stores.

use std::mem::offset_of;
use std::sync::{Arc, RwLock};

use cranelift_codegen::ir::{Function, InstructionData, Opcode};
use microlift::arch::x86_64::X86_64;
use microlift::arch::x86_64::context::RegisterContext;
use microlift::arch::x86_64::pin;
use microlift::backend::CraneliftBackend;
use microlift::core::exit::{ControlHeader, ExitReason, TransferKind};
use microlift::core::link::BlockLinkConfig;
use microlift::core::pin::PinnedAbi;
use microlift::core::split::SplitConfig;
use microlift::core::{AddressMode, LifterConfig, lift_to_code};
use microlift::cranelift_codegen;
use microlift::runtime::jit::{JitCompiler, JitRegion};
use microlift::runtime::{CodeCache, Step, ThreadRuntime, Translation};
use microlift::testkit::EXIT_TRAMPOLINE;

const CALLER: u64 = 0x1000;
const RESUME: u64 = 0x100D;
const CALLEE: u64 = 0x200C;
const ROWS: u32 = 4096;

/// Calls `CALLEE` three times. `rcx` is not pinned, so it crosses every link in the context.
#[rustfmt::skip]
const CALL_LOOP: &[u8] = &[
    0x48, 0xC7, 0xC1, 0x03, 0x00, 0x00, 0x00,  // mov rcx, 3
    0x51,                                      // again: push rcx
    0xE8, 0xFF, 0x0F, 0x00, 0x00,              // call CALLEE
    0x59,                                      // pop rcx
    0x48, 0xFF, 0xC9,                          // dec rcx
    0x75, 0xF4,                                // jnz again
    0x48, 0xC7, 0xC7, 0x09, 0x00, 0x00, 0x00,  // mov rdi, 9
    0xC3,                                      // ret
];

/// `add rbx, 7 ; ret`
const ADD_7: &[u8] = &[0x48, 0x83, 0xC3, 0x07, 0xC3];

/// Calls `double` inside the region, then `CALLEE` outside it, then `double` again.
#[rustfmt::skip]
const MIXED_CALLS: &[u8] = &[
    0xE8, 0x0D, 0x00, 0x00, 0x00,              // 1000: call double
    0xE8, 0x02, 0x10, 0x00, 0x00,              // 1005: call CALLEE
    0xE8, 0x03, 0x00, 0x00, 0x00,              // 100a: call double
    0xC3,                                      // 100f: ret
    0xCC, 0xCC,
    0x48, 0x01, 0xDB,                          // 1012: double: add rbx, rbx
    0xC3,                                      //       ret
];

/// Four ways, as `MIXED_CALLS` has that many resume points in one granule.
fn table() -> BlockLinkConfig {
    BlockLinkConfig::new(ROWS).with_ways(4).pinned(
        PinnedAbi::new()
            .with(pin::RSP)
            .with(pin::RAX)
            .with(pin::RBX),
    )
}

fn config(max_shared: Option<u32>) -> LifterConfig {
    LifterConfig {
        address_mode: AddressMode::Direct,
        block_link: Some(table()),
        link_cells: true,
        strict_resume: true,
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        direct_entries: max_shared.map(|max_shared| SplitConfig { max_shared }),
        ..LifterConfig::default()
    }
}

/// How a test turns a lift into code: every one must place and branch to the parts.
#[derive(Debug, Clone, Copy)]
enum Compiler {
    Module,
    Arena,
}

fn translate(bytes: &[u8], at: u64, config: LifterConfig, compiler: Compiler) -> Translation {
    let code = lift_to_code::<X86_64>(bytes, at, config).expect("lift");
    match compiler {
        Compiler::Module => Translation::compile(code, at).expect("compile"),
        Compiler::Arena => {
            let mut flags = cranelift_codegen::settings::builder();
            cranelift_codegen::settings::Configurable::set(&mut flags, "is_pic", "true").unwrap();
            // The x86-64 backend refuses a tail call without frame pointers.
            cranelift_codegen::settings::Configurable::set(
                &mut flags,
                "preserve_frame_pointers",
                "true",
            )
            .unwrap();
            let flags = cranelift_codegen::settings::Flags::new(flags);
            let isa = CraneliftBackend::native_isa(flags, &[]).unwrap();
            let region = JitCompiler::new(isa).unwrap().compile(code).unwrap();
            Translation::from_owned(
                region.region,
                at,
                region.resume_points,
                region.covered,
                region.data_dependencies,
                region.link_sites,
                JitRegion::owner(),
            )
        }
    }
}

struct Guest {
    runtime: ThreadRuntime,
    cache: Arc<RwLock<CodeCache>>,
    _stack: Vec<u64>,
}

impl Guest {
    /// `caller` and `ADD_7`, linked through both cells and the table.
    fn new(caller: &[u8], config: &LifterConfig, compiler: Compiler) -> Self {
        let cache = Arc::new(RwLock::new(CodeCache::new()));
        let mut runtime = ThreadRuntime::new(table(), Arc::clone(&cache));
        for (bytes, at) in [(caller, CALLER), (ADD_7, CALLEE)] {
            let translation = translate(bytes, at, config.clone(), compiler);
            let translation = cache.write().unwrap().insert(translation);
            runtime.publish(&translation);
        }
        let mut stack = vec![0u64; 256];
        *stack.last_mut().unwrap() = EXIT_TRAMPOLINE;
        runtime.ctx.rsp = stack.as_ptr() as u64 + 255 * 8;
        runtime.ctx.rip = CALLER;
        Self {
            runtime,
            cache,
            _stack: stack,
        }
    }

    fn step(&mut self) -> Step {
        // SAFETY: every translation was compiled by this test for this context and table.
        unsafe { self.runtime.step() }
    }
}

const OFFSET_OF_PC: i32 = offset_of!(RegisterContext, rip) as i32;

/// Whether `func` finds its block from the context's PC.
fn dispatches(func: &Function) -> bool {
    let layout = func
        .layout
        .blocks()
        .flat_map(|b| func.layout.block_insts(b));
    layout.into_iter().any(|inst| {
        matches!(
            func.dfg.insts[inst],
            InstructionData::Load { opcode: Opcode::Load, offset, .. }
                if i32::from(offset) == OFFSET_OF_PC
        )
    })
}

#[test]
fn each_entry_gets_a_part_that_never_reads_the_pc() {
    let code = lift_to_code::<X86_64>(CALL_LOOP, CALLER, config(Some(16))).unwrap();
    assert_eq!(code.resume_points, [CALLER, RESUME]);
    assert_eq!(code.resume_parts, [0, 1]);
    assert_eq!(code.parts.len(), 2);
    assert!(dispatches(&code.func), "the router serves the host");
    assert!(!code.parts.iter().any(dispatches));
}

/// With nothing to route between, the thunk is what refuses a PC the body never checks.
#[test]
fn a_region_with_one_entry_needs_no_router() {
    for mode in [
        AddressMode::Direct,
        AddressMode::ImageBaseRelative,
        AddressMode::Relocated,
    ] {
        for compiler in [Compiler::Module, Compiler::Arena] {
            let config = LifterConfig {
                address_mode: mode,
                ..config(Some(16))
            };
            let code = lift_to_code::<X86_64>(ADD_7, CALLEE, config.clone()).unwrap();
            assert!(code.parts.is_empty());
            assert!(!dispatches(&code.func));

            let region = translate(ADD_7, CALLEE, config.clone(), compiler);
            let mut guest = Guest::new(CALL_LOOP, &config, compiler);
            guest.runtime.ctx.rip = CALLEE + 4;
            // SAFETY: as `Guest::step`.
            let refused = unsafe { microlift::runtime::enter(&region, &mut guest.runtime.ctx) };
            assert_eq!(refused.exit, ExitReason::UnknownJump, "{mode:?}");
            assert_eq!(
                TransferKind::try_from(guest.runtime.ctx.exit_code),
                Ok(TransferKind::NoResumePoint)
            );
            assert_eq!(guest.runtime.ctx.rbx, 0, "nothing ran");

            guest.runtime.ctx.rip = CALLEE;
            assert_eq!(guest.step(), Step::Exit(ExitReason::Return), "{mode:?}");
            assert_eq!(guest.runtime.ctx.rbx, 7);
        }
    }
}

/// Where code ends at calls, recursion returns outside the region: it must stay a jump.
#[test]
fn recursion_that_returns_outside_the_region_is_one_part() {
    // dec rbx ; jz +5 ; call CALLER - the return address is past the end.
    let bytes = [0x48, 0xFF, 0xCB, 0x74, 0x05, 0xE8, 0xF6, 0xFF, 0xFF, 0xFF];
    let code = lift_to_code::<X86_64>(&bytes, CALLER, config(Some(16))).unwrap();
    assert!(code.parts.is_empty());
    assert_eq!(code.resume_points, [CALLER]);
    let targets: Vec<u64> = code.link_sites.iter().map(|site| site.target).collect();
    assert_eq!(targets, [CALLER + 10], "only where the branch leaves");
}

#[test]
fn a_part_has_no_cell_for_a_return_to_another_part() {
    let code = lift_to_code::<X86_64>(CALL_LOOP, CALLER, config(Some(16))).unwrap();
    let targets: Vec<u64> = code.link_sites.iter().map(|site| site.target).collect();
    assert_eq!(targets, [CALLEE]);
}

#[test]
fn the_setting_is_off_by_default_and_inert_without_pinned_links() {
    let whole = lift_to_code::<X86_64>(CALL_LOOP, CALLER, config(None)).unwrap();
    assert!(whole.parts.is_empty() && whole.resume_parts.is_empty());

    let unpinned = LifterConfig {
        block_link: Some(BlockLinkConfig::new(ROWS)),
        ..config(Some(16))
    };
    let code = lift_to_code::<X86_64>(CALL_LOOP, CALLER, unpinned).unwrap();
    assert!(code.parts.is_empty() && code.resume_parts.is_empty());
}

#[test]
fn two_lifts_split_the_same_way() {
    let lift = || {
        let code = lift_to_code::<X86_64>(MIXED_CALLS, CALLER, config(Some(2))).unwrap();
        let parts: Vec<String> = code.parts.iter().map(|f| f.display().to_string()).collect();
        (code.func.display().to_string(), parts, code.link_sites)
    };
    assert_eq!(lift(), lift());
}

/// The same answer whole, copied, and cut into a base, in every address mode and compiler.
#[test]
fn a_split_region_computes_what_the_whole_one_does() {
    for (program, rbx) in [(CALL_LOOP, 1 + 3 * 7), (MIXED_CALLS, (2 + 7) * 2)] {
        for mode in [
            AddressMode::Direct,
            AddressMode::ImageBaseRelative,
            AddressMode::Relocated,
        ] {
            for max_shared in [None, Some(0), Some(1), Some(4), Some(64)] {
                for compiler in [Compiler::Module, Compiler::Arena] {
                    let config = LifterConfig {
                        address_mode: mode,
                        ..config(max_shared)
                    };
                    let mut guest = Guest::new(program, &config, compiler);
                    guest.runtime.ctx.rbx = 1;
                    let what = format!("{rbx}, {mode:?}, {max_shared:?}, {compiler:?}");

                    let step = guest.step();
                    assert_eq!(step, Step::Exit(ExitReason::Return), "{what}");
                    assert_eq!(guest.runtime.ctx.rbx, rbx, "{what}");
                    assert_eq!(guest.runtime.stats().lookups, 1, "one host entry: {what}");
                }
            }
        }
    }
}

#[test]
fn a_row_names_the_part_for_its_own_address() {
    let region = translate(CALL_LOOP, CALLER, config(Some(16)), Compiler::Arena);
    let entry = region.row(CALLER).code;
    let resume = region.row(RESUME).code;
    assert_ne!(entry, resume);
    assert!(![entry, resume].contains(&(region.link_target as u64)));
}

#[test]
fn the_host_enters_at_any_resume_point_and_is_refused_elsewhere() {
    let region = translate(CALL_LOOP, CALLER, config(Some(16)), Compiler::Arena);
    let mut guest = Guest::new(CALL_LOOP, &config(Some(16)), Compiler::Arena);

    // `again`, a block of both parts that is no entry.
    guest.runtime.ctx.rip = CALLER + 7;
    guest.runtime.ctx.rbx = 5;
    // SAFETY: as `Guest::step`.
    let refused = unsafe { microlift::runtime::enter(&region, &mut guest.runtime.ctx) };
    assert_eq!(refused.exit, ExitReason::UnknownJump);
    assert_eq!(
        TransferKind::try_from(guest.runtime.ctx.exit_code),
        Ok(TransferKind::NoResumePoint)
    );
    assert_eq!(guest.runtime.ctx.rip, CALLER + 7);
    assert_eq!(guest.runtime.ctx.rbx, 5);

    // The return of the last call, with its saved `rcx` on the stack.
    guest.runtime.ctx.rsp -= 8;
    // SAFETY: inside the guest's stack.
    unsafe { *(guest.runtime.ctx.rsp as *mut u64) = 1 };
    guest.runtime.ctx.rip = RESUME;
    assert_eq!(guest.step(), Step::Exit(ExitReason::Return));
    assert_eq!(guest.runtime.ctx.rdi, 9);
}

#[test]
fn invalidating_any_part_retires_the_region_and_its_direct_links() {
    let mut guest = Guest::new(CALL_LOOP, &config(Some(16)), Compiler::Arena);
    let callee = guest.cache.read().unwrap().peek(CALLEE).cloned().unwrap();
    // `mov rdi, 9`, which only the return's part holds.
    guest.runtime.invalidate_range(CALLER + 0x13, 1);

    assert!(guest.cache.read().unwrap().peek(CALLER).is_none());
    assert!(guest.runtime.table().get(CALLER).is_none());
    assert!(guest.runtime.table().get(RESUME).is_none());

    // A return to the retired code must reach the host, not the part.
    guest.runtime.ctx.rip = CALLEE;
    guest.runtime.ctx.rsp -= 8;
    // SAFETY: inside the guest's stack.
    unsafe { *(guest.runtime.ctx.rsp as *mut u64) = RESUME };
    // SAFETY: as `Guest::step`.
    let entered = unsafe { microlift::runtime::enter(&callee, &mut guest.runtime.ctx) };
    assert_eq!(entered.exit, ExitReason::UnknownJump);
    assert_eq!(guest.runtime.ctx.rip, RESUME);
}

#[test]
fn every_part_is_in_the_guest_map() {
    let mut flags = cranelift_codegen::settings::builder();
    cranelift_codegen::settings::Configurable::set(&mut flags, "is_pic", "true").unwrap();
    cranelift_codegen::settings::Configurable::set(&mut flags, "preserve_frame_pointers", "true")
        .unwrap();
    let flags = cranelift_codegen::settings::Flags::new(flags);
    let isa = CraneliftBackend::native_isa(flags, &[]).unwrap();
    let code = lift_to_code::<X86_64>(CALL_LOOP, CALLER, config(Some(16))).unwrap();
    let region = JitCompiler::new(isa).unwrap().compile(code).unwrap();

    let base = region.region.link_target as u64;
    let part = |i: usize| (region.region.direct_entries[i] as u64 - base) as u32;
    // `mov rcx, 3` is only in the first part and `mov rdi, 9` only in the second.
    let first: Vec<_> = region.map.ranges_for(CALLER).collect();
    let second: Vec<_> = region.map.ranges_for(CALLER + 0x13).collect();
    assert!(!first.is_empty() && !second.is_empty());
    assert!(first.iter().all(|r| (part(0)..part(1)).contains(&r.start)));
    assert!(second.iter().all(|r| r.start >= part(1)));
}

/// Pinned, a link's successor reads none of the exit's details, so only a path that cannot
/// link any more may store them.
#[test]
fn a_pinned_link_stores_no_exit_details() {
    let header = offset_of!(RegisterContext, control);
    let details = [
        header + offset_of!(ControlHeader, exit_reason),
        header + offset_of!(ControlHeader, exit_code),
        header + offset_of!(ControlHeader, imported_function_va),
        header + offset_of!(ControlHeader, image_base),
    ];
    // `call rax`
    let indirect_call: &[u8] = &[0xFF, 0xD0];
    // `jmp rax`
    let indirect_jump: &[u8] = &[0xFF, 0xE0];
    for cells in [false, true] {
        for program in [CALL_LOOP, ADD_7, indirect_call, indirect_jump] {
            let config = LifterConfig {
                link_cells: cells,
                // Its exit is not linkable and would store its own reason.
                exit_trampoline_address: None,
                ..config(None)
            };
            let func = lift_to_code::<X86_64>(program, CALLER, config)
                .unwrap()
                .func;
            let mut links = 0;
            for block in func.layout.blocks() {
                let last = func.layout.last_inst(block).unwrap();
                let leaves_open = match func.dfg.insts[last].opcode() {
                    Opcode::ReturnCallIndirect => {
                        links += 1;
                        true
                    }
                    opcode => opcode == Opcode::Brif,
                };
                for inst in func.layout.block_insts(block).filter(|_| leaves_open) {
                    if let InstructionData::Store { offset, .. } = func.dfg.insts[inst] {
                        assert!(
                            !details.contains(&(i32::from(offset) as usize)),
                            "cells {cells}: {} in {block}",
                            func.dfg.display_inst(inst)
                        );
                    }
                }
            }
            assert!(links > 0, "the program links");
        }
    }
}
