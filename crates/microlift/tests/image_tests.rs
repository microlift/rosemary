//! Relocatable lifts and the multi-region image: no host pointer reaches the code, and an
//! image loaded at any slide runs like the JIT.

use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use microlift::arch::x86_64::X86_64;
use std::sync::Arc;

use microlift::backend::ArtifactBackend;
use microlift::core::abi::CallAbi;
use microlift::core::bridge::BridgeImport;
use microlift::core::symbol::{HostSymbol, HostSymbolKind};
use microlift::core::{AddressMode, LifterConfig, lift_to_code};
use microlift::cranelift_codegen::isa::TargetIsa;
use microlift::cranelift_codegen::settings::{self, Configurable};
use microlift::function_traits::{DynamicSymbol, FunctionArgumentType};
use microlift::image::GotTarget;
use microlift::image::compile::PicCompiler;
use microlift::image::file::Writer;
use microlift::runtime::image::{LoadedRegion, MappedImage, SymbolResolver};
use microlift::runtime::jit::JitCompiler;
use microlift::testkit::prelude::*;
use microlift::testkit::{DEFAULT_LIFT_BASE, EXIT_TRAMPOLINE};

const FAST_VA: u64 = 0x2000;
const BRIDGE_VA: u64 = 0x3000;
const SLOT_VA: u64 = 0x4000;

/// `call FAST; call BRIDGE; call SLOT; lea rax, [rip]; ret` at `DEFAULT_LIFT_BASE`.
fn three_imports_and_a_guest_address() -> Vec<u8> {
    let mut bytes = Vec::new();
    for target in [FAST_VA, BRIDGE_VA, SLOT_VA] {
        let next = DEFAULT_LIFT_BASE + bytes.len() as u64 + 5;
        bytes.push(0xE8);
        bytes.extend_from_slice(&((target as i64 - next as i64) as i32).to_le_bytes());
    }
    bytes.extend_from_slice(&[0x48, 0x8D, 0x05, 0, 0, 0, 0]);
    bytes.push(0xC3);
    bytes
}

fn fake_symbol(name: &'static str, address: usize) -> DynamicSymbol {
    DynamicSymbol {
        name,
        value: address as *mut _,
        arg_types: vec![FunctionArgumentType::Pointer, FunctionArgumentType::Pointer],
        is_ellipsis_function: false,
        has_execution_side_effects: false,
    }
}

/// A config whose every host reference sits at `host + k`, slid by `slide`.
fn config_at(host: usize, slide: u64, slot: &'static AtomicPtr<()>) -> LifterConfig {
    let mut config = LifterConfig {
        address_mode: AddressMode::Relocated,
        guest_slide: slide,
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        ..LifterConfig::default()
    };
    config.register_fast_import_from(
        FAST_VA,
        "libfast.dylib",
        fake_symbol("_fast", host + 0x10),
        CallAbi::sysv_amd64(),
    );
    config.register_bridge_import(
        BRIDGE_VA,
        BridgeImport::direct("direct", (host + 0x20) as *const u8),
    );
    config.register_bridge_import(SLOT_VA, BridgeImport::slot("slotted", slot));
    config
}

fn pic_isa() -> Arc<dyn TargetIsa> {
    let mut flags = settings::builder();
    flags.set("is_pic", "true").unwrap();
    ArtifactBackend::get_isa(None, Some(settings::Flags::new(flags)), &[]).expect("isa")
}

fn scratch_path() -> std::path::PathBuf {
    use std::sync::atomic::AtomicUsize;
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "microlift-image-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// A scratch file, already unlinked.
fn scratch() -> std::fs::File {
    let path = scratch_path();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    file
}

/// An image file, linked until dropped: Darwin will not map an unlinked file's code
/// into a reservation.
struct ImageFile {
    file: std::fs::File,
    path: std::path::PathBuf,
}

impl std::ops::Deref for ImageFile {
    type Target = std::fs::File;
    fn deref(&self) -> &std::fs::File {
        &self.file
    }
}

impl std::ops::DerefMut for ImageFile {
    fn deref_mut(&mut self) -> &mut std::fs::File {
        &mut self.file
    }
}

impl Drop for ImageFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// An image file holding a region lifted at each of `at`, open read-only as a
/// loader opens one: Darwin maps no file executable while it is open for writing.
fn image_file(config: LifterConfig, bytes: &[u8], at: &[u64]) -> ImageFile {
    let fingerprint = config.codegen_fingerprint();
    let compiler = PicCompiler::new(pic_isa()).unwrap();
    let path = scratch_path();
    let out = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    let mut writer = Writer::new(out, scratch(), 1, fingerprint).unwrap();
    for &base in at {
        let code = lift_to_code::<X86_64>(bytes, base, config.clone()).expect("lift");
        writer
            .add(&compiler.compile(code).expect("compile"))
            .unwrap();
    }
    drop(writer.finish(b"user").unwrap());
    ImageFile {
        file: std::fs::File::open(&path).unwrap(),
        path,
    }
}

fn image_bytes(config: LifterConfig, bytes: &[u8]) -> Vec<u8> {
    use std::io::{Read, Seek};
    let mut file = image_file(config, bytes, &[DEFAULT_LIFT_BASE]);
    let mut out = Vec::new();
    file.rewind().unwrap();
    file.read_to_end(&mut out).unwrap();
    out
}

fn load(file: &std::fs::File, resolver: &Resolver) -> MappedImage {
    let mut image = MappedImage::open(file).expect("map");
    image.bind(resolver).expect("bind");
    image.map_code().expect("map code");
    image
}

fn region_at(image: &MappedImage, pc: u64) -> Option<LoadedRegion> {
    image.region(image.lookup(pc)?).expect("region")
}

static SLOT_A: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());
static SLOT_B: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());

#[test]
fn an_image_holds_no_host_or_guest_run_time_address() {
    let bytes = three_imports_and_a_guest_address();
    let first = image_bytes(config_at(0x1111_0000, 0, &SLOT_A), &bytes);
    let second = image_bytes(config_at(0x2222_0000, 0x7000_0000, &SLOT_B), &bytes);
    assert_eq!(first, second);

    let compiler = PicCompiler::new(pic_isa()).unwrap();
    let code = lift_to_code::<X86_64>(
        &bytes,
        DEFAULT_LIFT_BASE,
        config_at(0x1111_0000, 0, &SLOT_A),
    )
    .expect("lift");
    let object = compiler.compile(code).unwrap();
    let names: Vec<String> = object
        .code
        .targets
        .iter()
        .filter_map(|t| match t {
            GotTarget::Host(host) => Some(format!("{}`{}", host.provider, host.name)),
            GotTarget::GuestAddress(_) => Some("slide".into()),
            _ => None,
        })
        .collect();
    for expected in ["libfast.dylib`_fast", "`direct", "`slotted", "slide"] {
        assert!(
            names.iter().any(|n| n == expected),
            "{expected} missing from {names:?}"
        );
    }
}

#[test]
fn lifting_twice_builds_the_same_image() {
    let bytes = three_imports_and_a_guest_address();
    assert_eq!(
        image_bytes(config_at(0x1111_0000, 0, &SLOT_A), &bytes),
        image_bytes(config_at(0x1111_0000, 0, &SLOT_A), &bytes)
    );
}

unsafe extern "C" fn forty() -> u64 {
    40
}

unsafe extern "C" fn two() -> u64 {
    2
}

#[test]
fn one_name_from_two_providers_calls_two_functions() {
    // call 0x2000; mov rbx, rax; call 0x3000; add rax, rbx; ret
    let bytes = [
        0xE8, 0xFB, 0x0F, 0x00, 0x00, 0x48, 0x89, 0xC3, 0xE8, 0xF3, 0x1F, 0x00, 0x00, 0x48, 0x01,
        0xD8, 0xC3,
    ];
    let out = LiftTest::new(&bytes)
        .no_unicorn()
        .with_config(|c| {
            c.register_fast_import_from(
                0x2000,
                "libA.dylib",
                DynamicSymbol::new("_value", forty as unsafe extern "C" fn() -> u64),
                CallAbi::sysv_amd64(),
            );
            c.register_fast_import_from(
                0x3000,
                "libB.dylib",
                DynamicSymbol::new("_value", two as unsafe extern "C" fn() -> u64),
                CallAbi::sysv_amd64(),
            );
        })
        .run();
    assert_eq!(out.exit, ExitReason::Return);
    assert_eq!(out.ctx.rax, 42);
}

unsafe extern "C" fn add_one(x: u64) -> u64 {
    x + 1
}

struct Resolver {
    slide: u64,
}

impl SymbolResolver for Resolver {
    fn resolve(&self, symbol: &HostSymbol) -> Option<usize> {
        match &*symbol.name {
            "_add_one" if matches!(symbol.kind, HostSymbolKind::Function(_)) => {
                Some(add_one as *const () as usize)
            }
            "record" => Some(record_callee as *const () as usize),
            _ => None,
        }
    }

    fn guest_slide(&self) -> u64 {
        self.slide
    }
}

/// Enters `entry` with `rdi` and a stack returning to the exit trampoline.
fn run(entry: *const u8, rip: u64, rdi: u64) -> RegisterContext {
    let mut stack = vec![0u64; 64];
    let rsp = stack.as_mut_ptr() as u64 + 63 * 8;
    unsafe { *(rsp as *mut u64) = EXIT_TRAMPOLINE };
    let mut ctx = RegisterContext {
        rsp,
        rip,
        rdi,
        ..RegisterContext::default()
    };
    let f: unsafe extern "C" fn(*mut RegisterContext) = unsafe { std::mem::transmute(entry) };
    unsafe { f(&mut ctx) };
    ctx
}

#[test]
fn a_loaded_image_runs_at_its_slide() {
    // call 0x2000; lea rdx, [rip]; ret
    let bytes = [
        0xE8, 0xFB, 0x0F, 0x00, 0x00, 0x48, 0x8D, 0x15, 0, 0, 0, 0, 0xC3,
    ];
    let mut config = LifterConfig {
        address_mode: AddressMode::Relocated,
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        ..LifterConfig::default()
    };
    config.register_fast_import_from(
        0x2000,
        "libone.dylib",
        DynamicSymbol::new("_add_one", add_one as unsafe extern "C" fn(u64) -> u64),
        CallAbi::sysv_amd64(),
    );
    let file = image_file(config, &bytes, &[DEFAULT_LIFT_BASE]);

    for slide in [0, 0x5_0000_0000] {
        let image = load(&file, &Resolver { slide });
        assert_eq!(image.region_count(), 1);
        assert_eq!(image.user(), b"user");
        #[cfg(target_os = "macos")]
        assert!(image.in_place(), "the signed code was copied, not mapped");
        let region = region_at(&image, DEFAULT_LIFT_BASE + slide).expect("a region");
        let translation = &region.translation;
        assert_eq!(translation.resume_points[0], DEFAULT_LIFT_BASE + slide);
        let ctx = run(translation.entry, DEFAULT_LIFT_BASE + slide, 41);
        assert_eq!(ctx.exit_reason, ExitReason::Return as u32);
        assert_eq!(ctx.rax, 42);
        assert_eq!(ctx.rdx, DEFAULT_LIFT_BASE + 12 + slide);
    }
}

static RECORDED_CALLEE: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" fn record_callee(_ctx: *mut RegisterContext, callee: u64) -> u32 {
    RECORDED_CALLEE.store(callee, Ordering::Relaxed);
    0
}

#[test]
fn an_import_handed_to_the_host_is_slid() {
    // call BRIDGE_VA; call FAST_VA; ret
    let mut bytes = Vec::new();
    for target in [BRIDGE_VA, FAST_VA] {
        let next = DEFAULT_LIFT_BASE + bytes.len() as u64 + 5;
        bytes.push(0xE8);
        bytes.extend_from_slice(&((target as i64 - next as i64) as i32).to_le_bytes());
    }
    bytes.push(0xC3);
    let mut config = LifterConfig {
        address_mode: AddressMode::Relocated,
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        ..LifterConfig::default()
    };
    config.register_bridge_import(
        BRIDGE_VA,
        BridgeImport::direct("record", record_callee as *const u8),
    );
    config.register_slow_import(FAST_VA);
    let file = image_file(config, &bytes, &[DEFAULT_LIFT_BASE]);

    for slide in [0, 0x5_0000_0000] {
        let image = load(&file, &Resolver { slide });
        let region = region_at(&image, DEFAULT_LIFT_BASE + slide).expect("a region");
        let ctx = run(region.translation.entry, DEFAULT_LIFT_BASE + slide, 0);
        assert_eq!(RECORDED_CALLEE.load(Ordering::Relaxed), BRIDGE_VA + slide);
        assert_eq!(ctx.exit_reason, ExitReason::ImportedFunctionCall as u32);
        assert_eq!(ctx.imported_function_va, FAST_VA + slide);
    }
}

#[test]
fn a_region_naming_a_missing_symbol_is_refused() {
    let file = image_file(
        config_at(0x1111_0000, 0, &SLOT_A),
        &three_imports_and_a_guest_address(),
        &[DEFAULT_LIFT_BASE],
    );
    let image = load(&file, &Resolver { slide: 0 });
    let index = image.lookup(DEFAULT_LIFT_BASE).expect("indexed");
    assert!(
        image.region(index).unwrap().is_none(),
        "published a region whose imports nothing provides"
    );
}

#[test]
fn a_region_keeps_its_guest_code_map_through_a_file() {
    // top: add rax, rbx; dec rcx; jnz top; lea rdx, [rip]; ret
    let bytes = [
        0x48, 0x01, 0xD8, 0x48, 0xFF, 0xC9, 0x75, 0xF8, 0x48, 0x8D, 0x15, 0, 0, 0, 0, 0xC3,
    ];
    let config = LifterConfig {
        address_mode: AddressMode::Relocated,
        ..LifterConfig::default()
    };
    let code = lift_to_code::<X86_64>(&bytes, DEFAULT_LIFT_BASE, config.clone()).unwrap();
    let compiled = PicCompiler::new(pic_isa()).unwrap().compile(code).unwrap();
    assert!(compiled.meta.map.ranges().len() > 1);

    let file = image_file(config, &bytes, &[DEFAULT_LIFT_BASE]);
    let image = load(&file, &Resolver { slide: 0 });
    let region = region_at(&image, DEFAULT_LIFT_BASE).expect("a region");
    assert_eq!(region.map, compiled.meta.map);
}

#[test]
fn a_region_loaded_at_a_slide_maps_host_code_to_slid_guest_addresses() {
    // top: add rax, rbx; dec rcx; jnz top; lea rdx, [rip]; ret
    let bytes = [
        0x48, 0x01, 0xD8, 0x48, 0xFF, 0xC9, 0x75, 0xF8, 0x48, 0x8D, 0x15, 0, 0, 0, 0, 0xC3,
    ];
    let config = LifterConfig {
        address_mode: AddressMode::Relocated,
        ..LifterConfig::default()
    };
    let file = image_file(config, &bytes, &[DEFAULT_LIFT_BASE]);
    let slide = 0x5_0000_0000;
    let unslid = region_at(&load(&file, &Resolver { slide: 0 }), DEFAULT_LIFT_BASE).unwrap();
    let image = load(&file, &Resolver { slide });
    let region = region_at(&image, DEFAULT_LIFT_BASE + slide).expect("a region");

    let slid_vas: Vec<u64> = unslid.map.ranges().iter().map(|r| r.guest_va + slide).collect();
    let vas: Vec<u64> = region.map.ranges().iter().map(|r| r.guest_va).collect();
    assert_eq!(vas, slid_vas);
}

#[test]
fn helpers_are_emitted_once_per_image() {
    // fld tbyte [rsi]; fld tbyte [rdx]; faddp; fstp tbyte [rcx]; ret
    let bytes = [0xDB, 0x2E, 0xDB, 0x2A, 0xDE, 0xC1, 0xDB, 0x39, 0xC3];
    let config = LifterConfig {
        address_mode: AddressMode::Relocated,
        ..LifterConfig::default()
    };
    let lift = |at| lift_to_code::<X86_64>(&bytes, at, config.clone()).expect("lift");
    let first = lift(0x1000);
    assert_eq!(first.helpers.len(), 1, "an x87 add is an outlined helper");

    let compiler = PicCompiler::new(pic_isa()).unwrap();
    let object = compiler.compile(first).unwrap();
    let helper = object.helpers[0].1.text.len() as u64;
    let region = object.code.text.len() as u64;

    let mut writer = Writer::new(scratch(), scratch(), 1, 0).unwrap();
    writer.add(&object).unwrap();
    writer
        .add(&compiler.compile(lift(0x5000)).unwrap())
        .unwrap();
    assert_eq!(writer.region_count(), 2);
    assert!(
        writer.text_len() < 2 * helper + 2 * region,
        "a second region re-emitted the helper: {} bytes",
        writer.text_len()
    );
}

#[test]
fn regions_are_found_at_every_resume_point_and_nowhere_else() {
    // lea rax, [rip]; ret
    let bytes = [0x48, 0x8D, 0x05, 0, 0, 0, 0, 0xC3];
    let config = LifterConfig {
        address_mode: AddressMode::Relocated,
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        ..LifterConfig::default()
    };
    let file = image_file(config, &bytes, &[0x1000, 0x9000, 0x5000]);
    let image = load(&file, &Resolver { slide: 0x40_0000 });
    for (pc, index) in [(0x1000, 0), (0x9000, 1), (0x5000, 2)] {
        assert_eq!(image.lookup(pc + 0x40_0000), Some(index));
        let region = image.region(index).unwrap().unwrap();
        let ctx = run(region.translation.entry, pc + 0x40_0000, 0);
        assert_eq!(ctx.rax, pc + 7 + 0x40_0000);
    }
    assert_eq!(image.lookup(0x1000), None);
    assert_eq!(image.lookup(0x1004 + 0x40_0000), None);
}

#[test]
fn the_position_independent_jit_runs_at_any_slide() {
    // call 0x2000; lea rdx, [rip]; ret
    let bytes = [
        0xE8, 0xFB, 0x0F, 0x00, 0x00, 0x48, 0x8D, 0x15, 0, 0, 0, 0, 0xC3,
    ];
    let jit = JitCompiler::new(pic_isa()).unwrap();
    for slide in [0, 0x5_0000_0000] {
        let mut config = LifterConfig {
            address_mode: AddressMode::Relocated,
            guest_slide: slide,
            exit_trampoline_address: Some(EXIT_TRAMPOLINE),
            ..LifterConfig::default()
        };
        config.register_fast_import_from(
            0x2000,
            "libone.dylib",
            DynamicSymbol::new("_add_one", add_one as unsafe extern "C" fn(u64) -> u64),
            CallAbi::sysv_amd64(),
        );
        let code = lift_to_code::<X86_64>(&bytes, DEFAULT_LIFT_BASE, config).unwrap();
        let compiled = jit.compile(code).unwrap();
        let ctx = run(compiled.region.entry, DEFAULT_LIFT_BASE + slide, 41);
        assert_eq!(ctx.exit_reason, ExitReason::Return as u32);
        assert_eq!(ctx.rax, 42);
        assert_eq!(ctx.rdx, DEFAULT_LIFT_BASE + 12 + slide);
    }
}

#[test]
fn the_jit_resolves_the_guest_slide() {
    // lea rax, [rip]; ret
    let bytes = [0x48, 0x8D, 0x05, 0, 0, 0, 0, 0xC3];
    for slide in [0, 0x10_0000] {
        let out = LiftTest::new(&bytes)
            .no_unicorn()
            .address_mode(AddressMode::Relocated)
            .with_config(|c| c.guest_slide = slide)
            .run();
        assert_eq!(out.exit, ExitReason::Return);
        assert_eq!(out.ctx.rax, DEFAULT_LIFT_BASE + 7 + slide);
    }
}

#[test]
fn one_symbol_bound_to_two_addresses_demotes_the_second_site() {
    // call 0x2000; mov rbx, rax; call 0x3000; add rax, rbx; ret
    let bytes = [
        0xE8, 0xFB, 0x0F, 0x00, 0x00, 0x48, 0x89, 0xC3, 0xE8, 0xF3, 0x1F, 0x00, 0x00, 0x48, 0x01,
        0xD8, 0xC3,
    ];
    let mut config = LifterConfig::default();
    for (va, f) in [
        (0x2000, forty as unsafe extern "C" fn() -> u64),
        (0x3000, two as unsafe extern "C" fn() -> u64),
    ] {
        config.register_fast_import_from(
            va,
            "libsame.dylib",
            DynamicSymbol::new("_value", f),
            CallAbi::sysv_amd64(),
        );
    }
    let code = lift_to_code::<X86_64>(&bytes, DEFAULT_LIFT_BASE, config).expect("lift");
    assert_eq!(
        code.imports.len(),
        1,
        "the second site must not reuse the first's callee"
    );
}

#[test]
fn image_metadata_scratch_may_start_at_a_nonzero_cursor() {
    use std::io::{Read, Seek, Write};
    use microlift::image::file::View;

    let mut meta = scratch();
    meta.write_all(b"old scratch contents").unwrap();
    let mut writer = Writer::new(scratch(), meta, 0, 0).unwrap();
    let code = lift_to_code::<X86_64>(&[0xc3], DEFAULT_LIFT_BASE, LifterConfig::default()).unwrap();
    let region = PicCompiler::new(pic_isa()).unwrap().compile(code).unwrap();
    writer.add(&region).unwrap();
    let mut image = writer.finish(&[]).unwrap();
    image.rewind().unwrap();
    let mut bytes = Vec::new();
    image.read_to_end(&mut bytes).unwrap();
    let view = View::parse(&bytes).unwrap();
    assert_eq!(view.meta(&view.record(0).unwrap(), &[]).unwrap().0, region.meta);
}

#[test]
fn replacing_a_longer_image_discards_its_old_tail() {
    let original = scratch();
    original.set_len(1 << 20).unwrap();
    let rewritten = Writer::new(original, scratch(), 0, 0).unwrap().finish(b"ok").unwrap();
    let fresh = Writer::new(scratch(), scratch(), 0, 0).unwrap().finish(b"ok").unwrap();
    assert_eq!(rewritten.metadata().unwrap().len(), fresh.metadata().unwrap().len());
}

#[test]
fn a_region_records_the_symbols_its_outlined_helper_loads() {
    use std::io::{Read, Seek};
    use microlift::image::{CodeObject, RegionMeta, RegionObject};
    use microlift::image::file::{SharedEntry, View};

    let symbol = HostSymbol::libcall("example_helper_libcall");
    let helper = CodeObject {
        text: vec![0xc3],
        targets: vec![GotTarget::Host(symbol.clone())],
        ..Default::default()
    };
    let object = RegionObject {
        code: CodeObject {
            text: vec![0xc3], targets: vec![GotTarget::Helper("helper")], ..Default::default()
        },
        entry: 0, link_target: 0, tables: vec![],
        helpers: vec![("helper", Arc::new(helper))], meta: RegionMeta::default(),
    };
    let mut writer = Writer::new(scratch(), scratch(), 0, 0).unwrap();
    writer.add(&object).unwrap();
    let mut image = writer.finish(&[]).unwrap();
    image.rewind().unwrap();
    let mut bytes = Vec::new();
    image.read_to_end(&mut bytes).unwrap();
    let view = View::parse(&bytes).unwrap();
    let slots = view.meta(&view.record(0).unwrap(), &[]).unwrap().1;
    let symbols = view.shared().unwrap();
    assert!(slots.iter().any(|&i| symbols[i as usize] == SharedEntry::Host(symbol.clone())));
}

#[test]
fn a_slid_image_invalidates_at_its_lift_time_bytes() {
    let file = image_file(LifterConfig::default(), &[0x90, 0xc3], &[DEFAULT_LIFT_BASE]);
    let image = load(&file, &Resolver { slide: 0x5000 });
    let entry = DEFAULT_LIFT_BASE + 0x5000;
    let mut cache = microlift::runtime::CodeCache::new();
    cache.insert(region_at(&image, entry).unwrap().translation);
    assert_eq!(cache.invalidate_range(DEFAULT_LIFT_BASE, 1), [entry]);
}

#[test]
fn cached_import_answers_distinguish_argument_placement_and_variadic_calls() {
    use microlift::core::{FastImport, bridge::ImportKind, symbol::ImportDecision};
    let original = FastImport::new("host", fake_symbol("f", 1), CallAbi::sysv_amd64());
    let answer = |import| ImportDecision::of(Some(&ImportKind::Fast(import)));
    let mut swapped = original.clone();
    swapped.abi.int_arg_regs.swap(0, 1);
    assert_ne!(answer(original.clone()), answer(swapped));
    let mut variadic = original.clone();
    variadic.symbol.is_ellipsis_function = true;
    assert_ne!(answer(original), answer(variadic));
}

#[test]
fn a_jit_body_stays_aligned_after_an_odd_number_of_got_slots() {
    let jit = JitCompiler::new(pic_isa()).unwrap();
    let config = LifterConfig {
        address_mode: AddressMode::Relocated,
        ..Default::default()
    };
    let bytes = [0x48, 0x8d, 0x05, 0, 0, 0, 0, 0xc3]; // lea rax,[rip]; ret
    let code = lift_to_code::<X86_64>(&bytes, DEFAULT_LIFT_BASE, config.clone()).unwrap();
    let object = jit.compiler().compile(code).unwrap();
    assert_eq!(
        object.code.targets,
        [GotTarget::GuestAddress(DEFAULT_LIFT_BASE)]
    );
    let code = lift_to_code::<X86_64>(&bytes, DEFAULT_LIFT_BASE, config).unwrap();
    let region = jit.compile(code).unwrap().region;
    assert!((region.link_target as u64).is_multiple_of(microlift::image::TEXT_ALIGN));
}

#[test]
fn series_fast_import_diagnostic_name_does_not_invalidate_saved_code() {
    use microlift::core::{FastImport, bridge::ImportKind, symbol::ImportDecision};
    let decision = |name| {
        let mut abi = CallAbi::sysv_amd64();
        abi.name = name;
        let import = FastImport::new("lib", fake_symbol("lookup", 0), abi);
        ImportDecision::of(Some(&ImportKind::Fast(import)))
    };
    assert_eq!(decision("system-default"), decision("named-by-embedder"));
}

#[test]
fn series_helper_can_reference_a_table_in_its_own_region() {
    use microlift::core::DataObject;
    use microlift::image::{CodeObject, RegionMeta, RegionObject};
    let code = |target| CodeObject {
        text: vec![0xc3], targets: vec![target], ..Default::default()
    };
    let object = RegionObject {
        code: code(GotTarget::Helper("lookup")), entry: 0, link_target: 0,
        helpers: vec![("lookup", Arc::new(code(GotTarget::Table("coefficients"))))],
        tables: vec![DataObject { name: "coefficients", bytes: vec![1, 3, 5], align: 1 }],
        meta: RegionMeta::default(),
    };
    let mut writer = Writer::new(scratch(), scratch(), 0, 0).unwrap();
    writer.add(&object).unwrap();
    assert_eq!(writer.region_count(), 1);
}

#[test]
fn direct_entries_survive_the_file_and_the_slide() {
    use microlift::core::link::BlockLinkConfig;
    use microlift::core::pin::PinnedAbi;
    use microlift::core::split::SplitConfig;

    let config = LifterConfig {
        address_mode: AddressMode::Relocated,
        block_link: Some(
            BlockLinkConfig::new(1024)
                .pinned(PinnedAbi::new().with(microlift::arch::x86_64::pin::RSP)),
        ),
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        direct_entries: Some(SplitConfig { max_shared: 16 }),
        ..LifterConfig::default()
    };
    // call +0x100 ; mov rax, 7 ; ret
    let bytes = [
        0xE8, 0x00, 0x01, 0x00, 0x00, 0x48, 0xC7, 0xC0, 0x07, 0, 0, 0, 0xC3,
    ];
    let slide = 0x5000;
    let file = image_file(config, &bytes, &[DEFAULT_LIFT_BASE]);
    let image = load(&file, &Resolver { slide });
    let resume = DEFAULT_LIFT_BASE + 5 + slide;
    let translation = region_at(&image, resume).unwrap().translation;

    let entry = translation.row(DEFAULT_LIFT_BASE + slide).code;
    let returned = translation.row(resume).code;
    assert_ne!(entry, returned);
    assert!(![entry, returned].contains(&(translation.link_target as u64)));
    assert_eq!(run(translation.entry, resume, 0).rax, 7);
}

#[test]
fn a_supersede_flag_survives_the_file_and_the_slide() {
    use microlift::core::exit::TransferKind;
    use microlift::core::link::BlockLinkConfig;
    use microlift::core::pin::PinnedAbi;

    let config = LifterConfig {
        address_mode: AddressMode::Relocated,
        block_link: Some(
            BlockLinkConfig::new(1024)
                .pinned(PinnedAbi::new().with(microlift::arch::x86_64::pin::RSP)),
        ),
        link_cells: true,
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        supersedable: true,
        ..LifterConfig::default()
    };
    // mov rax, 7 ; ret
    let bytes = [0x48, 0xC7, 0xC0, 0x07, 0, 0, 0, 0xC3];
    let slide = 0x5000;
    let file = image_file(config, &bytes, &[DEFAULT_LIFT_BASE]);
    let image = load(&file, &Resolver { slide });
    let start = DEFAULT_LIFT_BASE + slide;
    let translation = region_at(&image, start).unwrap().translation;
    assert!(translation.is_supersedable());
    assert_eq!(run(translation.entry, start, 0).rax, 7);

    translation.supersede();
    let ctx = run(translation.entry, start, 0);
    assert_eq!(ctx.rax, 0);
    assert_eq!(
        TransferKind::try_from(ctx.exit_code),
        Ok(TransferKind::Superseded)
    );
}

#[test]
fn shared_entry_code_checks_each_regions_own_pc() {
    use microlift::arch::x86_64::pin;
    use microlift::core::link::BlockLinkConfig;
    use microlift::core::pin::PinnedAbi;
    use microlift::core::split::SplitConfig;

    let config = LifterConfig {
        address_mode: AddressMode::Relocated,
        block_link: Some(BlockLinkConfig::new(1024).pinned(PinnedAbi::new().with(pin::RSP))),
        direct_entries: Some(SplitConfig { max_shared: 16 }),
        strict_resume: true,
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        ..LifterConfig::default()
    };
    let first = DEFAULT_LIFT_BASE;
    let second = first + 0x1000;
    let slide = 0x5000;
    let file = image_file(config, &[0xc3], &[first, second]);
    let image = load(&file, &Resolver { slide });
    let second_entry = region_at(&image, second + slide).unwrap().translation.entry;
    assert_eq!(
        run(second_entry, second + slide, 0).exit_reason,
        ExitReason::Return as u32
    );
    assert_eq!(
        run(second_entry, first + slide, 0).exit_reason,
        ExitReason::UnknownJump as u32
    );
}

#[cfg(target_arch = "aarch64")]
#[test]
fn xmm_state_survives_links_through_a_scalar_host_import() {
    use microlift::arch::x86_64::pin;
    use microlift::core::link::{BlockLinkConfig, BlockLinkEntry};
    use microlift::core::pin::PinnedAbi;

    // No other slot keeps the scalar body pinned.
    let abi = PinnedAbi::new()
        .with_all((0..16).map(pin::xmm))
        .with_lazy_vectors();
    let links = BlockLinkConfig::new(1024).pinned(abi);
    let mut config = LifterConfig {
        address_mode: AddressMode::Relocated,
        use_vector_xmm: true,
        block_link: Some(links),
        exit_trampoline_address: Some(EXIT_TRAMPOLINE),
        ..LifterConfig::default()
    };
    let vector = DEFAULT_LIFT_BASE;
    let scalar = vector + 0x100;
    let leaf = scalar + 0x100;
    config.register_fast_import_from(
        FAST_VA,
        "libone.dylib",
        DynamicSymbol::new("_add_one", add_one as unsafe extern "C" fn(u64) -> u64),
        CallAbi::sysv_amd64(),
    );
    // paddq xmm15, xmm0; ret
    let simd = [0x66, 0x44, 0x0f, 0xd4, 0xf8, 0xc3];
    let mut call = vec![0xe8];
    call.extend_from_slice(&((FAST_VA as i64 - scalar as i64 - 5) as i32).to_le_bytes());
    call.push(0xc3);
    let body = lift_to_code::<X86_64>(&call, scalar, config.clone())
        .unwrap()
        .func;
    assert!(
        body.signature
            .params
            .iter()
            .all(|p| !p.value_type.is_vector())
    );
    let vector_file = image_file(config.clone(), &simd, &[vector]);
    let scalar_file = image_file(config.clone(), &call, &[scalar]);
    let leaf_file = image_file(config, &[0xc3], &[leaf]);
    let images =
        [&vector_file, &scalar_file, &leaf_file].map(|file| load(file, &Resolver { slide: 0 }));
    let mut rows = vec![BlockLinkEntry::default(); links.entries as usize];
    for (pc, image) in [vector, scalar, leaf].into_iter().zip(&images) {
        rows[links.slot(pc)] = region_at(image, pc).unwrap().translation.row(pc);
    }
    for (start, returns, additions) in [
        (vector, [leaf, scalar, EXIT_TRAMPOLINE], 1),
        (scalar, [vector, leaf, EXIT_TRAMPOLINE], 1),
        (vector, [scalar, vector, EXIT_TRAMPOLINE], 2),
    ] {
        let mut stack = returns;
        let mut ctx = RegisterContext {
            rsp: stack.as_mut_ptr() as u64,
            rip: start,
            rdi: 41,
            link_table: rows.as_mut_ptr(),
            ..RegisterContext::default()
        };
        let mut expected = std::array::from_fn::<_, 16, _>(|i| [i as u64 + 1, 99 - i as u64]);
        ctx.xmm.0 = expected;
        for lane in 0..2 {
            expected[15][lane] += additions * expected[0][lane];
        }
        let entry = region_at(&images[usize::from(start == scalar)], start)
            .unwrap()
            .translation
            .entry;
        let run: unsafe extern "C" fn(*mut RegisterContext) = unsafe { std::mem::transmute(entry) };
        unsafe { run(&mut ctx) };
        assert_eq!(ctx.exit_reason, ExitReason::Return as u32);
        assert_eq!(ctx.rax, 42);
        assert_eq!(ctx.xmm.0, expected);
    }
}
