//! The side stack: returns that reach their caller through its pad, and what happens to
//! those that do not match.
#![cfg(target_arch = "aarch64")]

use std::sync::{Arc, RwLock};

use cranelift_codegen::settings::{self, Configurable};
use microlift::arch::x86_64::X86_64;
use microlift::arch::x86_64::context::RegisterContext;
use microlift::arch::x86_64::pin;
use microlift::backend::CraneliftBackend;
use microlift::core::bridge::{BridgeImport, RESUME_CALLED};
use microlift::core::exit::{ExitReason, TransferKind};
use microlift::core::link::BlockLinkConfig;
use microlift::core::pin::PinnedAbi;
use microlift::core::sidestack::{SideStackConfig, SideStackEntry};
use microlift::core::split::SplitConfig;
use microlift::core::{AddressMode, LifterConfig, lift_to_code};
use microlift::cranelift_codegen;
use microlift::runtime::jit::{JitCompiler, JitRegion};
use microlift::runtime::{CodeCache, Step, ThreadRuntime, Translation};
use microlift::testkit::EXIT_TRAMPOLINE;

const CALLER: u64 = 0x1000;
const RESUME: u64 = 0x1005;
const CALLEE: u64 = 0x2000;
const OTHER: u64 = 0x3000;
const IMPORT: u64 = 0x5000;
const PAIRS: u32 = 8;

/// `call CALLEE ; add rbx, 1 ; ret`
#[rustfmt::skip]
const CALL: &[u8] = &[
    0xE8, 0xFB, 0x0F, 0x00, 0x00,
    0x48, 0x83, 0xC3, 0x01,
    0xC3,
];

/// `add rbx, 100 ; ret`
const ADD_100: &[u8] = &[0x48, 0x83, 0xC3, 0x64, 0xC3];

/// `cpuid ; ret`, whose `cpuid` returns to the host.
const PAUSE: &[u8] = &[0x0F, 0xA2, 0xC3];

#[derive(Debug, Clone, Copy)]
enum Compiler {
    Module,
    Arena,
}

fn table() -> BlockLinkConfig {
    BlockLinkConfig::new(4096).with_ways(4).pinned(
        PinnedAbi::new()
            .with(pin::RSP)
            .with(pin::RAX)
            .with(pin::RBX),
    )
}

fn config() -> LifterConfig {
    LifterConfig {
        address_mode: AddressMode::Direct,
        block_link: Some(table()),
        link_cells: true,
        strict_resume: true,
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        side_stack: Some(SideStackConfig::new(PAIRS)),
        ..LifterConfig::default()
    }
}

/// With regions whole, and split at each entry.
fn configs() -> [LifterConfig; 2] {
    let split = LifterConfig {
        direct_entries: Some(SplitConfig { max_shared: 16 }),
        ..config()
    };
    [config(), split]
}

fn flags(pinned_reg: bool) -> settings::Flags {
    let mut flags = settings::builder();
    flags.set("is_pic", "true").unwrap();
    let pinned_reg = if pinned_reg { "true" } else { "false" };
    flags.set("enable_pinned_reg", pinned_reg).unwrap();
    settings::Flags::new(flags)
}

fn translate(bytes: &[u8], at: u64, config: &LifterConfig, compiler: Compiler) -> Translation {
    let code = lift_to_code::<X86_64>(bytes, at, config.clone()).expect("lift");
    match compiler {
        Compiler::Module => {
            let mut plain = settings::builder();
            plain.set("enable_pinned_reg", "true").unwrap();
            let module = CraneliftBackend::with_flags(settings::Flags::new(plain), &[]).unwrap();
            Translation::compile_with(code, at, module).expect("compile")
        }
        Compiler::Arena => {
            let isa = CraneliftBackend::native_isa(flags(true), &[]).unwrap();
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
    config: LifterConfig,
    compiler: Compiler,
    stack: Vec<u64>,
}

impl Guest {
    fn new(config: &LifterConfig, regions: &[(&[u8], u64)]) -> Self {
        Self::with_compiler(config, Compiler::Arena, regions)
    }

    fn with_compiler(config: &LifterConfig, compiler: Compiler, regions: &[(&[u8], u64)]) -> Self {
        let cache = Arc::new(RwLock::new(CodeCache::new()));
        let runtime = ThreadRuntime::new(table(), Arc::clone(&cache))
            .with_side_stack(config.side_stack.unwrap());
        let mut guest = Self {
            runtime,
            cache,
            config: config.clone(),
            compiler,
            stack: vec![0; 1 << 16],
        };
        for &(bytes, at) in regions {
            guest.insert(bytes, at);
        }
        *guest.stack.last_mut().unwrap() = EXIT_TRAMPOLINE;
        guest.runtime.ctx.rsp = guest.stack.last().unwrap() as *const u64 as u64;
        guest.runtime.ctx.rip = CALLER;
        guest
    }

    /// Publishes a row for `at` alone, so without its pad a return goes to the host.
    fn insert(&mut self, bytes: &[u8], at: u64) {
        let translation = translate(bytes, at, &self.config, self.compiler);
        let translation = self.cache.write().unwrap().insert(translation);
        assert!(self.runtime.publish_at(&translation, at));
    }

    fn row(&self, pc: u64) -> u64 {
        self.runtime.table().get(pc).unwrap() as *const _ as u64
    }

    fn step(&mut self) -> Step {
        // SAFETY: every translation was compiled by this test for this context and table.
        unsafe { self.runtime.step() }
    }

    /// Runs to the end in one entry, and checks that as many pairs were popped as pushed.
    fn run_linked(&mut self) {
        let top = self.runtime.ctx.side_stack;
        assert_eq!(self.step(), Step::Exit(ExitReason::Return), "{}", self.at());
        assert_eq!(self.runtime.ctx.side_stack, top, "out of step");
    }

    /// Runs to the end, answering transfers; returns how many entries it took.
    fn run(&mut self) -> usize {
        for entries in 1..100_000 {
            match self.step() {
                Step::Exit(ExitReason::Return) => return entries,
                Step::Exit(ExitReason::UnknownJump) => {
                    let ctx = &mut self.runtime.ctx;
                    if ctx.exit_code == TransferKind::DirectCall as u32 {
                        ctx.rip = ctx.imported_function_va;
                    }
                }
                other => panic!("{other:?} {}", self.at()),
            }
        }
        panic!("never finished: {}", self.at())
    }

    fn at(&self) -> String {
        let ctx = &self.runtime.ctx;
        format!("at {:#x}, exit code {}", ctx.rip, ctx.exit_code)
    }
}

#[test]
fn a_return_reaches_its_caller_without_a_link_row() {
    for address_mode in [
        AddressMode::Direct,
        AddressMode::ImageBaseRelative,
        AddressMode::Relocated,
    ] {
        for compiler in [Compiler::Module, Compiler::Arena] {
            for config in configs() {
                let config = LifterConfig {
                    address_mode,
                    ..config
                };
                let regions: &[(&[u8], u64)] = &[(CALL, CALLER), (ADD_100, CALLEE)];
                let mut guest = Guest::with_compiler(&config, compiler, regions);
                guest.run_linked();
                assert_eq!(guest.runtime.ctx.rbx, 101, "{address_mode:?} {compiler:?}");
            }
        }
    }
}

#[test]
fn an_indirect_call_returns_through_its_pad() {
    // call rax ; add rbx, 1 ; ret
    let call = [0xFF, 0xD0, 0x48, 0x83, 0xC3, 0x01, 0xC3];
    for config in configs() {
        let mut guest = Guest::new(&config, &[(&call, CALLER), (ADD_100, CALLEE)]);
        guest.runtime.ctx.rax = CALLEE;
        guest.run_linked();
        assert_eq!(guest.runtime.ctx.rbx, 101);
    }
}

#[test]
fn a_tail_called_function_returns_to_the_original_caller() {
    // jmp OTHER
    let jump = [0xE9, 0xFB, 0x0F, 0x00, 0x00];
    for config in configs() {
        let regions: &[(&[u8], u64)] = &[(CALL, CALLER), (&jump, CALLEE), (ADD_100, OTHER)];
        let mut guest = Guest::new(&config, regions);
        guest.run_linked();
        assert_eq!(guest.runtime.ctx.rbx, 101);
    }
}

#[test]
fn a_call_inside_the_region_stays_in_step_with_calls_that_leave_it() {
    #[rustfmt::skip]
    let mixed = [
        0xE8, 0x0D, 0x00, 0x00, 0x00,              // 1000: call double
        0xE8, 0xF6, 0x0F, 0x00, 0x00,              // 1005: call CALLEE
        0xE8, 0x03, 0x00, 0x00, 0x00,              // 100a: call double
        0xC3,                                      // 100f: ret
        0xCC, 0xCC,
        0x48, 0x01, 0xDB,                          // 1012: double: add rbx, rbx
        0xC3,
    ];
    for config in configs() {
        let mut guest = Guest::new(&config, &[(&mixed, CALLER), (ADD_100, CALLEE)]);
        guest.runtime.ctx.rbx = 1;
        guest.run_linked();
        assert_eq!(guest.runtime.ctx.rbx, 204);
    }
}

#[test]
fn a_call_that_only_reads_the_pc_pushes_no_pair() {
    #[rustfmt::skip]
    let reads_pc = [
        0xE8, 0x00, 0x00, 0x00, 0x00,              // 1000: call 1005
        0x58,                                      // 1005: pop rax
        0xE8, 0xF5, 0x0F, 0x00, 0x00,              // 1006: call CALLEE
        0xC3,                                      // 100b: ret
    ];
    for config in configs() {
        let mut guest = Guest::new(&config, &[(&reads_pc, CALLER), (ADD_100, CALLEE)]);
        guest.run_linked();
        assert_eq!(guest.runtime.ctx.rax, RESUME);
        assert_eq!(guest.runtime.ctx.rbx, 100);
    }
}

#[test]
fn a_return_to_anywhere_else_goes_there() {
    // add qword ptr [rsp], 4 ; ret - skips the caller's `add rbx, 1`.
    let skips = [0x48, 0x83, 0x04, 0x24, 0x04, 0xC3];
    for config in configs() {
        let mut guest = Guest::new(&config, &[(CALL, CALLER), (&skips, CALLEE)]);
        let top = guest.runtime.ctx.side_stack;
        assert_eq!(guest.step(), Step::Exit(ExitReason::UnknownJump));
        assert_eq!(guest.runtime.ctx.rip, RESUME + 4);
        assert_eq!(guest.runtime.ctx.side_stack, top, "the pair was popped");
        guest.insert(&CALL[9..], RESUME + 4);
        assert_eq!(guest.run(), 1);
        assert_eq!(guest.runtime.ctx.rbx, 0);
    }
}

/// As `longjmp` does.
#[test]
fn a_return_past_abandoned_frames_reaches_the_right_caller() {
    #[rustfmt::skip]
    let call_other = [
        0xE8, 0xFB, 0x0F, 0x00, 0x00,              // 2000: call OTHER
        0x0F, 0x0B,                                // 2005: ud2
    ];
    // add rsp, 8 ; ret - returns from its caller.
    let abandons = [0x48, 0x83, 0xC4, 0x08, 0xC3];
    for config in configs() {
        let regions: &[(&[u8], u64)] = &[(CALL, CALLER), (&call_other, CALLEE), (&abandons, OTHER)];
        let mut guest = Guest::new(&config, regions);
        guest.run();
        assert_eq!(guest.runtime.ctx.rbx, 1);
    }
}

#[test]
fn a_call_that_is_not_linked_stays_in_step() {
    for config in configs() {
        let mut guest = Guest::new(&config, &[(CALL, CALLER)]);
        let top = guest.runtime.ctx.side_stack;
        assert_eq!(guest.step(), Step::Exit(ExitReason::UnknownJump));
        let links = guest.runtime.links().side_stack().unwrap();
        assert_eq!(
            links.pair_at(guest.runtime.ctx.side_stack).guest_pc,
            SideStackEntry::EMPTY.guest_pc
        );
        guest.runtime.ctx.rip = guest.runtime.ctx.imported_function_va;
        guest.insert(ADD_100, CALLEE);
        guest.run();
        assert_eq!(guest.runtime.ctx.rbx, 101);
        assert_eq!(guest.runtime.ctx.side_stack, top);
    }
}

#[test]
fn a_call_the_host_performs_is_recorded_by_the_host() {
    let mut links = microlift::runtime::ThreadLinks::new(table(), None)
        .with_side_stack(SideStackConfig::new(PAIRS));
    let mut ctx = RegisterContext::default();
    links.resume_side_stack(&mut ctx, None);
    let start = ctx.side_stack;
    links.note_call(&mut ctx);
    let pair = links.side_stack().unwrap().pair_at(ctx.side_stack);
    assert_eq!(pair, SideStackEntry::EMPTY);
    links.note_return(&mut ctx);
    assert_eq!(ctx.side_stack, start);
}

/// Calls `CALLEE` for the guest, as a host does whose import resolves to guest code. The
/// callee's link row, if any, is where `r15` says.
extern "C" fn call_guest(ctx: *mut RegisterContext, _import: u64) -> u32 {
    // SAFETY: the region's context, whose stack the test owns.
    unsafe {
        let ctx = &mut *ctx;
        ctx.rsp -= 8;
        *(ctx.rsp as *mut u64) = ctx.rip;
        ctx.rip = CALLEE;
        ctx.link_hit = ctx.r15;
        ctx.exit_reason = ExitReason::UnknownJump as u32;
        ctx.exit_code = TransferKind::IndirectJump as u32;
    }
    RESUME_CALLED
}

fn with_bridge(config: LifterConfig) -> LifterConfig {
    let mut config = config;
    let bridge = BridgeImport::direct("call-guest", call_guest as *const u8);
    config.register_bridge_import(IMPORT, bridge);
    config
}

/// `call IMPORT ; add rbx, 1 ; ret`
#[rustfmt::skip]
const CALL_IMPORT: &[u8] = &[
    0xE8, 0xFB, 0x3F, 0x00, 0x00,
    0x48, 0x83, 0xC3, 0x01,
    0xC3,
];

#[test]
fn a_call_a_bridge_performs_returns_through_its_pad() {
    for config in configs().map(with_bridge) {
        let regions: &[(&[u8], u64)] = &[(CALL_IMPORT, CALLER), (ADD_100, CALLEE)];
        let mut guest = Guest::new(&config, regions);
        guest.runtime.ctx.r15 = guest.row(CALLEE);
        guest.run_linked();
        assert_eq!(guest.runtime.ctx.rbx, 101);
        assert_eq!(guest.runtime.ctx.link_hit, 0);
    }
}

#[test]
fn a_bridge_reached_by_a_jump_pushes_no_pair_of_its_own() {
    #[rustfmt::skip]
    let call_stub = [
        0xE8, 0xFB, 0x1F, 0x00, 0x00,              // 1000: call OTHER
        0x48, 0x83, 0xC3, 0x01,
        0xC3,
    ];
    // jmp IMPORT
    let stub = [0xE9, 0xFB, 0x1F, 0x00, 0x00];
    for config in configs().map(with_bridge) {
        let regions: &[(&[u8], u64)] = &[(&call_stub, CALLER), (&stub, OTHER), (ADD_100, CALLEE)];
        let mut guest = Guest::new(&config, regions);
        guest.runtime.ctx.r15 = guest.row(CALLEE);
        guest.run_linked();
        assert_eq!(guest.runtime.ctx.rbx, 101);
    }
}

#[test]
fn a_call_a_bridge_performs_without_a_row_stays_in_step() {
    for config in configs().map(with_bridge) {
        let mut guest = Guest::new(&config, &[(CALL_IMPORT, CALLER), (ADD_100, CALLEE)]);
        let top = guest.runtime.ctx.side_stack;
        guest.run();
        assert_eq!(guest.runtime.ctx.rbx, 101);
        assert_eq!(guest.runtime.ctx.side_stack, top);
    }
}

#[rustfmt::skip]
const RECURSE: &[u8] = &[
    0x48, 0xFF, 0xC8,                              // 1000: dec rax
    0x74, 0x09,                                    // 1003: jz 100e
    0xE8, 0xF6, 0xFF, 0xFF, 0xFF,                  // 1005: call 1000
    0x48, 0x83, 0xC3, 0x01,                        // 100a: add rbx, 1
    0xC3,                                          // 100e: ret
];

/// The outer returns find pairs the recursion overwrote.
#[test]
fn recursion_deeper_than_the_side_stack_returns_everywhere() {
    for config in configs() {
        for depth in [1, u64::from(PAIRS), u64::from(PAIRS) + 1, 1000] {
            let mut guest = Guest::new(&config, &[(RECURSE, CALLER)]);
            let top = guest.runtime.ctx.side_stack;
            guest.runtime.ctx.rax = depth;
            guest.run();
            assert_eq!(guest.runtime.ctx.rbx, depth - 1, "depth {depth}");
            assert_eq!(guest.runtime.ctx.side_stack, top);
        }
    }
}

/// Each call would need at least the 16 bytes of a frame record.
#[test]
fn guest_calls_use_no_host_stack() {
    const DEPTH: usize = 1 << 20;
    const HOST_STACK: usize = 1 << 20;
    for config in configs() {
        let run = move || {
            let mut config = config;
            config.side_stack = Some(SideStackConfig::new(DEPTH as u32 * 2));
            let mut guest = Guest::new(&config, &[(RECURSE, CALLER)]);
            guest.stack = vec![0; DEPTH + 16];
            *guest.stack.last_mut().unwrap() = EXIT_TRAMPOLINE;
            guest.runtime.ctx.rsp = guest.stack.last().unwrap() as *const u64 as u64;
            guest.runtime.ctx.rax = DEPTH as u64;
            guest.run_linked();
            assert_eq!(guest.runtime.ctx.rbx, DEPTH as u64 - 1);
        };
        // `LifterConfig` is not `Send`; nothing it shares is used here.
        struct Assert<T>(T);
        unsafe impl<T> Send for Assert<T> {}
        let run = Assert(run);
        std::thread::Builder::new()
            .stack_size(HOST_STACK)
            .spawn(move || {
                let run = run;
                (run.0)()
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

#[test]
fn a_nested_entry_keeps_the_outer_pairs() {
    for config in configs() {
        let regions: &[(&[u8], u64)] = &[(CALL, CALLER), (PAUSE, CALLEE), (ADD_100, OTHER)];
        let mut guest = Guest::new(&config, regions);
        assert_eq!(guest.step(), Step::Exit(ExitReason::Cpuid));
        let outer = guest.runtime.ctx;
        let pair = |guest: &Guest| {
            let stack = guest.runtime.links().side_stack().unwrap();
            stack.pair_at(outer.side_stack)
        };
        let pushed = pair(&guest);
        assert_eq!(pushed.guest_pc, RESUME);

        let mut inner_stack = [0u64; 64];
        inner_stack[63] = EXIT_TRAMPOLINE;
        // push rbx ; call OTHER ; pop rcx ; ret
        let inner = [0x53, 0xE8, 0xFA, 0xEF, 0xFF, 0xFF, 0x59, 0xC3];
        guest.insert(&inner, 0x4000);
        let mut ctx = outer;
        let links = guest.runtime.links();
        links.resume_side_stack(&mut ctx, Some(&outer));
        ctx.rsp = &inner_stack[63] as *const u64 as u64;
        ctx.rip = 0x4000;
        guest.runtime.ctx = ctx;
        guest.run_linked();
        assert_eq!(guest.runtime.ctx.rbx, 100);

        assert_eq!(pair(&guest), pushed);
        guest.runtime.ctx = outer;
        assert_eq!(guest.step(), Step::Exit(ExitReason::Return));
        assert_eq!(guest.runtime.ctx.rbx, 1);
    }
}

/// `add rbx, 2 ; ret`, as a write over what `CALL` returns to.
const ADD_2: &[u8] = &[0x48, 0x83, 0xC3, 0x02, 0xC3];

#[test]
fn a_return_to_rewritten_code_runs_the_new_code() {
    for config in configs() {
        let mut guest = Guest::new(&config, &[(CALL, CALLER), (PAUSE, CALLEE)]);
        assert_eq!(guest.step(), Step::Exit(ExitReason::Cpuid));
        guest.runtime.invalidate_range(RESUME, 4);
        guest.insert(ADD_2, RESUME);
        guest.run();
        assert_eq!(guest.runtime.ctx.rbx, 2);
    }
}

/// The pad belongs to the replaced region, whose cells the cache no longer updates.
#[test]
fn a_pair_from_a_replaced_region_still_follows_later_writes() {
    for config in configs() {
        let mut guest = Guest::new(&config, &[(CALL, CALLER), (PAUSE, CALLEE)]);
        assert_eq!(guest.step(), Step::Exit(ExitReason::Cpuid));
        guest.insert(CALL, CALLER);
        assert_eq!(guest.cache.read().unwrap().retired_count(), 1);
        guest.runtime.invalidate_range(RESUME, 4);
        guest.insert(ADD_2, RESUME);
        guest.run();
        assert_eq!(guest.runtime.ctx.rbx, 2);
    }
}

#[test]
fn a_cleared_stack_only_costs_lookups() {
    for config in configs() {
        let mut guest = Guest::new(&config, &[(CALL, CALLER), (PAUSE, CALLEE)]);
        assert_eq!(guest.step(), Step::Exit(ExitReason::Cpuid));
        guest.runtime.clear_side_stack();
        assert_eq!(guest.run(), 2, "the return went to the host");
        assert_eq!(guest.runtime.ctx.rbx, 1);
    }
}

/// An empty pair must not match even the address a zeroed one would.
#[test]
fn an_empty_pair_does_not_match_a_return_to_zero() {
    let mut guest = Guest::new(&config(), &[(&ADD_100[4..], CALLER)]);
    *guest.stack.last_mut().unwrap() = 0;
    // A probe would match an empty row.
    guest.runtime.detach_table();
    assert_eq!(guest.step(), Step::Exit(ExitReason::UnknownJump));
    assert_eq!(guest.runtime.ctx.rip, 0);
}

#[test]
fn the_host_gets_its_pinned_register_back() {
    let mut guest = Guest::new(&config(), &[(CALL, CALLER), (ADD_100, CALLEE)]);
    let translation = guest.cache.read().unwrap().lookup(CALLER).unwrap();
    let mut kept = 0x1234_5678u64;
    // SAFETY: as `Guest::step`; `x21` is callee-saved, so the call must preserve it.
    unsafe {
        std::arch::asm!(
            "blr {entry}",
            entry = in(reg) translation.entry,
            inout("x0") &raw mut guest.runtime.ctx => _,
            inout("x21") kept,
            clobber_abi("C"),
        );
    }
    assert_eq!(kept, 0x1234_5678);
    assert_eq!(guest.runtime.ctx.rbx, 101);
}

#[test]
fn an_isa_that_allocates_the_pinned_register_is_refused() {
    let lift = || lift_to_code::<X86_64>(CALL, CALLER, config()).unwrap();
    let isa = CraneliftBackend::native_isa(flags(false), &[]).unwrap();
    assert!(JitCompiler::new(isa).unwrap().compile(lift()).is_err());
    assert!(Translation::compile(lift(), CALLER).is_err());
}

#[test]
fn without_link_cells_it_is_inert() {
    let off = LifterConfig {
        link_cells: false,
        ..config()
    };
    let without = LifterConfig {
        side_stack: None,
        ..off.clone()
    };
    let show = |config| {
        let code = lift_to_code::<X86_64>(CALL, CALLER, config).unwrap();
        assert!(code.parts.is_empty());
        code.func.display().to_string()
    };
    assert_eq!(show(off), show(without));
}

#[test]
fn returns_are_counted_only_on_request() {
    // add qword ptr [rsp], 4 ; ret
    let skips = [0x48, 0x83, 0x04, 0x24, 0x04, 0xC3];
    for config in configs() {
        for (callee, counts) in [(ADD_100, (1, 0)), (&skips[..], (0, 1))] {
            for count_returns in [true, false] {
                let side_stack = SideStackConfig::new(PAIRS).counting_returns(count_returns);
                let config = LifterConfig {
                    side_stack: Some(side_stack),
                    ..config.clone()
                };
                let mut guest = Guest::new(&config, &[(CALL, CALLER), (callee, CALLEE)]);
                guest.step();
                let ctx = &guest.runtime.ctx;
                let counted = (ctx.matched_returns, ctx.missed_returns);
                assert_eq!(counted, if count_returns { counts } else { (0, 0) });
            }
        }
    }
}
