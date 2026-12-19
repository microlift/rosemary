//! Superseded regions: once the host replaces one, every way in exits to the host.

use std::sync::{Arc, RwLock};

use microlift::arch::x86_64::X86_64;
use microlift::arch::x86_64::pin;
use microlift::core::exit::{ExitReason, TransferKind};
use microlift::core::link::{BlockLinkConfig, LinkSiteKind, SUPERSEDE_CELL};
use microlift::core::pin::PinnedAbi;
use microlift::core::split::SplitConfig;
use microlift::core::{AddressMode, LifterConfig, lift_to_code};
use microlift::runtime::{CodeCache, Step, ThreadRuntime, Translation};
use microlift::testkit::EXIT_TRAMPOLINE;

const CALLER: u64 = 0x1000;
const RESUME: u64 = 0x100D;
const CALLEE: u64 = 0x200C;
const ROWS: u32 = 4096;

/// Calls `CALLEE` three times, then sets `rdi` to the last byte of `mov rdi`.
#[rustfmt::skip]
fn call_loop(rdi: u8) -> Vec<u8> {
    vec![
        0x48, 0xC7, 0xC1, 0x03, 0x00, 0x00, 0x00,  // mov rcx, 3
        0x51,                                      // again: push rcx
        0xE8, 0xFF, 0x0F, 0x00, 0x00,              // call CALLEE
        0x59,                                      // pop rcx
        0x48, 0xFF, 0xC9,                          // dec rcx
        0x75, 0xF4,                                // jnz again
        0x48, 0xC7, 0xC7, rdi, 0x00, 0x00, 0x00,   // mov rdi, rdi
        0xC3,                                      // ret
    ]
}

/// `add rbx, 7 ; ret`
const ADD_7: &[u8] = &[0x48, 0x83, 0xC3, 0x07, 0xC3];

fn table() -> BlockLinkConfig {
    BlockLinkConfig::new(ROWS).with_ways(2).pinned(
        PinnedAbi::new()
            .with(pin::RSP)
            .with(pin::RAX)
            .with(pin::RBX),
    )
}

fn config(direct_entries: bool) -> LifterConfig {
    LifterConfig {
        address_mode: AddressMode::Direct,
        block_link: Some(table()),
        link_cells: true,
        strict_resume: true,
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        direct_entries: direct_entries.then_some(SplitConfig { max_shared: 16 }),
        supersedable: true,
        ..LifterConfig::default()
    }
}

fn translate(bytes: &[u8], at: u64, config: &LifterConfig) -> Translation {
    let code = lift_to_code::<X86_64>(bytes, at, config.clone()).expect("lift");
    Translation::compile(code, at).expect("compile")
}

struct Guest {
    runtime: ThreadRuntime,
    cache: Arc<RwLock<CodeCache>>,
    _stack: Vec<u64>,
}

impl Guest {
    /// `caller` at `CALLER` and `ADD_7` at `CALLEE`, published in this thread's table.
    fn new(caller: &[u8], config: &LifterConfig) -> Self {
        let cache = Arc::new(RwLock::new(CodeCache::new()));
        let mut runtime = ThreadRuntime::new(table(), Arc::clone(&cache));
        for (bytes, at) in [(caller, CALLER), (ADD_7, CALLEE)] {
            let translation = cache.write().unwrap().insert(translate(bytes, at, config));
            runtime.publish(&translation);
        }
        let mut stack = vec![0u64; 256];
        *stack.last_mut().unwrap() = EXIT_TRAMPOLINE;
        runtime.ctx.rsp = stack.as_ptr() as u64 + 255 * 8;
        runtime.ctx.rip = CALLER;
        runtime.ctx.rbx = 1;
        Self {
            runtime,
            cache,
            _stack: stack,
        }
    }

    /// Replace the caller in the cache only, as an upgrade does before this thread catches up.
    fn replace_caller(&mut self, caller: &[u8], config: &LifterConfig) -> Vec<Arc<Translation>> {
        let replacement = translate(caller, CALLER, config);
        self.cache.write().unwrap().insert_displacing(replacement).1
    }

    fn step(&mut self) -> Step {
        // SAFETY: every translation was compiled by this test for this context and table.
        unsafe { self.runtime.step() }
    }

    /// Steps to the end, counting the exits that only reported a superseded region.
    fn finish(&mut self) -> usize {
        let mut superseded = 0;
        loop {
            match self.step() {
                Step::Exit(ExitReason::UnknownJump) => {
                    assert_eq!(
                        TransferKind::try_from(self.runtime.ctx.exit_code),
                        Ok(TransferKind::Superseded)
                    );
                    superseded += 1;
                }
                Step::Exit(ExitReason::Return) => return superseded,
                other => panic!("{other:?}"),
            }
        }
    }
}

fn exit_kind(
    translation: &Translation,
    ctx: &mut microlift::arch::x86_64::context::RegisterContext,
) -> Option<TransferKind> {
    // SAFETY: compiled by this test for this context.
    let entered = unsafe { microlift::runtime::enter(translation, ctx) };
    (entered.exit == ExitReason::UnknownJump)
        .then(|| TransferKind::try_from(ctx.exit_code).ok())
        .flatten()
}

#[test]
fn the_flag_takes_cell_zero_and_only_when_asked() {
    let code = lift_to_code::<X86_64>(&call_loop(9), CALLER, config(false)).unwrap();
    assert_eq!(
        code.link_sites[SUPERSEDE_CELL].kind,
        LinkSiteKind::Supersede
    );
    assert_eq!(code.link_sites[1].target, CALLEE);

    let off = LifterConfig {
        supersedable: false,
        ..config(false)
    };
    let code = lift_to_code::<X86_64>(&call_loop(9), CALLER, off).unwrap();
    assert!(
        code.link_sites
            .iter()
            .all(|s| s.kind != LinkSiteKind::Supersede)
    );

    let without_cells = LifterConfig {
        link_cells: false,
        ..config(false)
    };
    let code = lift_to_code::<X86_64>(ADD_7, CALLEE, without_cells).unwrap();
    assert!(code.link_sites.is_empty(), "inert without cells");
}

#[test]
fn every_part_shares_the_one_flag() {
    let code = lift_to_code::<X86_64>(&call_loop(9), CALLER, config(true)).unwrap();
    assert_eq!(code.parts.len(), 2);
    let flags = code
        .link_sites
        .iter()
        .filter(|s| s.kind == LinkSiteKind::Supersede)
        .count();
    assert_eq!(flags, 1);
    assert_eq!(
        code.link_sites[SUPERSEDE_CELL].kind,
        LinkSiteKind::Supersede
    );
}

/// The flag's site names the region's own start, where other regions' cells link to.
#[test]
fn installing_links_never_sets_the_flag() {
    let config = config(false);
    let mut guest = Guest::new(&call_loop(9), &config);
    let callee = guest.cache.read().unwrap().peek(CALLEE).cloned().unwrap();
    assert!(callee.is_supersedable());
    assert!(!callee.is_superseded());
    // A second callee installs rows into every cell naming `CALLEE`, but not its own flag.
    let again = translate(ADD_7, CALLEE, &config);
    let again = guest.cache.write().unwrap().insert(again);
    assert!(!again.is_superseded());
    assert_eq!(guest.finish(), 0);
    assert_eq!(guest.runtime.ctx.rbx, 1 + 3 * 7);
}

#[test]
fn a_superseded_region_refuses_every_resume_point_before_running() {
    for direct_entries in [false, true] {
        let config = config(direct_entries);
        let region = translate(&call_loop(9), CALLER, &config);
        let mut guest = Guest::new(&call_loop(9), &config);
        region.supersede();
        assert!(region.is_superseded());
        for pc in [CALLER, RESUME] {
            guest.runtime.ctx.rip = pc;
            guest.runtime.ctx.rcx = 5;
            let kind = exit_kind(&region, &mut guest.runtime.ctx);
            assert_eq!(
                kind,
                Some(TransferKind::Superseded),
                "{pc:#x}, {direct_entries}"
            );
            assert_eq!(guest.runtime.ctx.rip, pc, "the PC is where to continue");
            assert_eq!(guest.runtime.ctx.rcx, 5, "nothing ran");
            assert_eq!(guest.runtime.ctx.rbx, 1);
        }
    }
}

#[test]
fn only_a_translation_left_with_no_resume_point_is_reported() {
    let mut guest = Guest::new(&call_loop(9), &config(false));
    // A region that answers only for `CALLER` leaves `RESUME` with the original.
    let partial = translate(&call_loop(9)[..8], CALLER, &config(false));
    assert!(!partial.resume_points.contains(&RESUME));
    let (_, unreachable) = guest.cache.write().unwrap().insert_displacing(partial);
    assert!(unreachable.is_empty());
    // Takes `CALLER` from the partial region and `RESUME` from the original.
    assert_eq!(
        guest.replace_caller(&call_loop(10), &config(false)).len(),
        2
    );
}

/// The tier-up bug: rows for the old caller survive until the thread catches up, and its
/// loop never asks the host. Superseding it sends each stale return to the host instead.
#[test]
fn a_thread_that_only_links_reaches_the_replacement() {
    for direct_entries in [false, true] {
        let config = config(direct_entries);

        let mut stale = Guest::new(&call_loop(9), &config);
        drop(stale.replace_caller(&call_loop(10), &config));
        assert_eq!(stale.finish(), 0);
        assert_eq!(
            stale.runtime.ctx.rdi, 9,
            "without the flag the old code finishes"
        );

        let mut guest = Guest::new(&call_loop(9), &config);
        let unreachable = guest.replace_caller(&call_loop(10), &config);
        assert_eq!(unreachable.len(), 1);
        unreachable.iter().for_each(|old| old.supersede());
        // Each return uses the stale row once more, and the host resumes in the replacement.
        assert_eq!(guest.finish(), 3, "{direct_entries}");
        assert_eq!(guest.runtime.ctx.rdi, 10, "{direct_entries}");
        assert_eq!(guest.runtime.ctx.rbx, 1 + 3 * 7, "{direct_entries}");
    }
}

#[test]
fn the_setting_changes_the_fingerprint() {
    let off = LifterConfig {
        supersedable: false,
        ..config(false)
    };
    assert_ne!(
        config(false).codegen_fingerprint(),
        off.codegen_fingerprint()
    );
}
