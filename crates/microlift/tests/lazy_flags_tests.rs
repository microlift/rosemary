//! Flags carried across pinned links as an operation (`arch::x86_64::lazy_flags`) must
//! read back exactly as the same instructions compute them inside one region.

use microlift::arch::x86_64::context::RegisterContext;
use microlift::arch::x86_64::pin;
use microlift::core::exit::ExitReason;
use microlift::core::link::{BlockLinkConfig, BlockLinkEntry};
use microlift::core::pin::PinnedAbi;
use microlift::core::{LifterConfig, lift_to_code, pinned_abi_for};
use microlift::arch::x86_64::X86_64;
use microlift::testkit::prelude::*;
use microlift::testkit::{DEFAULT_LIFT_BASE, EXIT_TRAMPOLINE, Harness};

const SECOND: u64 = 0x2000;
const THIRD: u64 = 0x3000;
const ROWS: u32 = 4096;

/// `pushfq ; pop rdx ; ret`: reads every flag before writing any.
const READ_FLAGS: &[u8] = &[0x9C, 0x5A, 0xC3];
/// `mov rbx, 7 ; ret`: writes no flag.
const NO_FLAGS: &[u8] = &[0x48, 0xC7, 0xC3, 0x07, 0x00, 0x00, 0x00, 0xC3];

fn abi() -> PinnedAbi {
    PinnedAbi::new()
        .with_all([pin::RSP, pin::RAX, pin::RBX, pin::RCX, pin::RDX])
        .with_all(pin::LAZY_FLAGS)
}

fn region(bytes: &[u8], at: u64) -> Harness {
    LiftTest::new(bytes)
        .at(at)
        .image_base(at)
        .with_config(|c| c.block_link = Some(BlockLinkConfig::new(ROWS).pinned(abi())))
        .compile()
        .expect("the region compiles")
}

fn publish(table: &mut [BlockLinkEntry], pc: u64, region: &Harness) {
    table[BlockLinkConfig::new(ROWS).slot(pc)] = BlockLinkEntry {
        guest_pc: pc,
        code: region.link_target as u64,
        image_base: pc,
        reserved: 0,
    };
}

fn ret_chain(harness: &mut Harness, addrs: &[u64]) {
    harness.ctx.rsp -= 8 * addrs.len() as u64;
    for (i, &addr) in addrs.iter().enumerate() {
        // SAFETY: inside the harness's own stack allocation.
        unsafe { *((harness.ctx.rsp + 8 * i as u64) as *mut u64) = addr };
    }
    // SAFETY: the word the last `ret` pops.
    unsafe { *((harness.ctx.rsp + 8 * addrs.len() as u64) as *mut u64) = EXIT_TRAMPOLINE };
}

#[derive(Clone, Copy)]
struct Start {
    rax: u64,
    rbx: u64,
    rcx: u64,
    flags: u8,
}

impl Start {
    fn apply(self, ctx: &mut RegisterContext) {
        ctx.rax = self.rax;
        ctx.rbx = self.rbx;
        ctx.rcx = self.rcx;
        let bit = |n: u8| (self.flags >> n) & 1;
        ctx.cf = bit(0);
        ctx.set_pf(bit(1) != 0);
        ctx.set_af(bit(2) != 0);
        ctx.zf = bit(3);
        ctx.sf = bit(4);
        ctx.of = bit(5);
    }
}

/// The flags as a host reads them.
fn flags(ctx: &RegisterContext) -> [bool; 6] {
    [
        ctx.cf != 0,
        ctx.pf(),
        ctx.af(),
        ctx.zf != 0,
        ctx.sf != 0,
        ctx.of != 0,
    ]
}

/// `regions` linked in order, the last returning to the host.
fn linked(regions: &[&[u8]], start: Start) -> RegisterContext {
    let addrs = [DEFAULT_LIFT_BASE, SECOND, THIRD];
    let harnesses: Vec<Harness> = regions
        .iter()
        .zip(addrs)
        .map(|(bytes, at)| region(bytes, at))
        .collect();
    let mut table = vec![BlockLinkEntry::default(); ROWS as usize];
    for (harness, &at) in harnesses.iter().zip(&addrs).skip(1) {
        publish(&mut table, at, harness);
    }
    let mut harnesses = harnesses;
    let first = &mut harnesses[0];
    start.apply(&mut first.ctx);
    ret_chain(first, &addrs[1..regions.len()]);
    first.ctx.link_table = table.as_mut_ptr();
    assert_eq!(first.enter(), ExitReason::Return);
    first.ctx.clone()
}

/// The same instructions in one region, without the `ret`s between them.
fn inline(regions: &[&[u8]], start: Start) -> RegisterContext {
    let mut bytes = Vec::new();
    for region in regions {
        bytes.extend_from_slice(&region[..region.len() - 1]);
    }
    bytes.push(0xC3);
    LiftTest::new(&bytes)
        .no_unicorn()
        .reg(|c| start.apply(c))
        .run()
        .ctx
}

fn assert_agree(regions: &[&[u8]], start: Start, what: &str) {
    let linked = linked(regions, start);
    let inline = inline(regions, start);
    assert_eq!(
        (linked.rax, linked.rdx, flags(&linked)),
        (inline.rax, inline.rdx, flags(&inline)),
        "{what}: rax, pushfq and the context's flags, from rax={:#x} rbx={:#x} rcx={} flags={:#08b}",
        start.rax,
        start.rbx,
        start.rcx,
        start.flags,
    );
}

/// Deterministic operands, weighted towards the edges where flags change.
fn starts() -> Vec<Start> {
    let edges = [
        0,
        1,
        0x7F,
        0x80,
        0xFF,
        0x7FFF,
        0x8000,
        0xFFFF,
        0x7FFF_FFFF,
        0x8000_0000,
        0xFFFF_FFFF,
        0x7FFF_FFFF_FFFF_FFFF,
        0x8000_0000_0000_0000,
        u64::MAX,
    ];
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut out = Vec::new();
    for &a in &edges {
        for &b in &edges {
            out.push(Start {
                rax: a,
                rbx: b,
                rcx: next() % 70,
                flags: next() as u8,
            });
        }
    }
    for _ in 0..200 {
        out.push(Start {
            rax: next(),
            rbx: next(),
            rcx: next() % 70,
            flags: next() as u8,
        });
    }
    out
}

/// `op rax, rbx` (or a unary/shift form) at each width, then `ret`.
fn writers() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let binary = [
        ("add", 0x00u8),
        ("or", 0x08),
        ("adc", 0x10),
        ("sbb", 0x18),
        ("and", 0x20),
        ("sub", 0x28),
        ("xor", 0x30),
        ("cmp", 0x38),
        ("test", 0x84),
    ];
    // `rm, reg` with rm = rax, reg = rbx.
    for (name, op8) in binary {
        let full = if name == "test" { 0x85 } else { op8 + 1 };
        out.push((format!("{name} al, bl"), vec![op8, 0xD8]));
        out.push((format!("{name} ax, bx"), vec![0x66, full, 0xD8]));
        out.push((format!("{name} eax, ebx"), vec![full, 0xD8]));
        out.push((format!("{name} rax, rbx"), vec![0x48, full, 0xD8]));
    }
    // Group 3/4/5 and shifts on rax, by `/digit`.
    let unary = [
        ("inc", 0xFEu8, 0xFFu8, 0u8),
        ("dec", 0xFE, 0xFF, 1),
        ("neg", 0xF6, 0xF7, 3),
        ("shl cl", 0xD2, 0xD3, 4),
        ("shr cl", 0xD2, 0xD3, 5),
        ("sar cl", 0xD2, 0xD3, 7),
        ("rol cl", 0xD2, 0xD3, 0),
        ("shl 1", 0xD0, 0xD1, 4),
    ];
    for (name, op8, full, digit) in unary {
        let modrm = 0xC0 | (digit << 3);
        out.push((format!("{name} al"), vec![op8, modrm]));
        out.push((format!("{name} ax"), vec![0x66, full, modrm]));
        out.push((format!("{name} eax"), vec![full, modrm]));
        out.push((format!("{name} rax"), vec![0x48, full, modrm]));
    }
    out.push(("imul eax, ebx".into(), vec![0x0F, 0xAF, 0xC3]));
    out.push(("imul rax, rbx".into(), vec![0x48, 0x0F, 0xAF, 0xC3]));
    out.push(("stc".into(), vec![0xF9]));
    out.push(("cmc".into(), vec![0xF5]));
    // `push rbx ; popfq`: every flag from a register.
    out.push(("popfq".into(), vec![0x53, 0x9D]));
    for (_, bytes) in &mut out {
        bytes.push(0xC3);
    }
    out
}

/// The writer's flags reach a reader in the next region, and the host after it.
#[test]
fn flags_read_after_a_link_agree_with_one_region() {
    for (name, writer) in writers() {
        for start in starts() {
            assert_agree(&[&writer, READ_FLAGS], start, &name);
        }
    }
}

/// The thunk decodes what the last region left encoded.
#[test]
fn flags_the_host_reads_agree_with_one_region() {
    for (name, writer) in writers() {
        for start in starts() {
            assert_agree(&[&writer], start, &name);
        }
    }
}

/// A region that writes no flag passes the encoding on unchanged.
#[test]
fn flags_survive_a_region_that_writes_none() {
    for (name, writer) in writers() {
        for start in starts().into_iter().step_by(7) {
            assert_agree(&[&writer, NO_FLAGS, READ_FLAGS], start, &name);
        }
    }
}

/// `inc` keeps CF from the previous region's encoding and replaces the rest.
#[test]
fn a_partial_writer_keeps_the_flags_it_does_not_write() {
    // `inc eax ; ret`, `dec rax ; ret`, `clc ; ret`
    let partial: [&[u8]; 3] = [&[0xFF, 0xC0, 0xC3], &[0x48, 0xFF, 0xC8, 0xC3], &[0xF8, 0xC3]];
    for (name, writer) in writers() {
        for second in partial {
            for start in starts().into_iter().step_by(5) {
                assert_agree(&[&writer, second, READ_FLAGS], start, &name);
            }
        }
    }
}

/// The three flag slots pin together; any subset disables pinning.
#[test]
fn the_flag_slots_are_all_or_nothing() {
    let mut config = LifterConfig::default();
    config.block_link = Some(BlockLinkConfig::new(ROWS).pinned(abi()));
    assert_eq!(pinned_abi_for::<X86_64>(&config).map(|a| a.len()), Some(8));

    let partial = PinnedAbi::new()
        .with(pin::RSP)
        .with(pin::LAZY_FLAGS[0])
        .with(pin::LAZY_FLAGS[1]);
    config.block_link = Some(BlockLinkConfig::new(ROWS).pinned(partial));
    assert!(pinned_abi_for::<X86_64>(&config).is_none());
    let code = lift_to_code::<X86_64>(READ_FLAGS, DEFAULT_LIFT_BASE, config).unwrap();
    assert!(code.entry_thunk.is_none());
}
