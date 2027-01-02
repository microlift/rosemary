use microlift::cranelift_codegen;
use microlift::cranelift_native;

use cranelift_codegen::isa::TargetFrontendConfig;
use cranelift_codegen::settings::{self, Configurable};
use microlift::MicroliftError;
use microlift::arch::{aarch64, x86_64};
use microlift::backend::CraneliftBackend;
use microlift::core::callret::CallRetConfig;
use microlift::core::fpenv::FpEnvironment;
use microlift::core::hostframe::HostFrameConfig;
use microlift::core::optimize::Optimization;
use microlift::core::pin::{PinnedAbi, PinnedReg};
use microlift::core::sidestack::SideStackConfig;
use microlift::core::specialize::IsaFeatures;
use microlift::core::split::SplitConfig;
use static_init::dynamic;

use crate::guest::{self, Arch, Guest, with_guest};

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
pub(crate) mod crypto;
#[cfg(all(test, target_arch = "aarch64", target_endian = "little"))]
mod tests_aarch64;
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod tso;

/// Lift executable code with the same memory model for the JIT, AOT and liftdump.
pub fn lift_region(
    bytes: &[u8],
    ip: u64,
    config: microlift::core::LifterConfig,
) -> microlift::Result<microlift::core::LiftedCode> {
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    if guest::arch() == Arch::X86_64 && opt_level().host_specific() {
        // Defer Microlift's fence pass so we can distinguish inserted
        // barriers from the guest's explicit memory-ordering instructions.
        let tso = config.total_store_order;
        let mut config = config;
        config.total_store_order = false;
        let mut code = microlift::core::lift_to_code::<x86_64::X86_64>(bytes, ip, config)?;
        crypto::specialize(&mut code);
        if tso {
            tso::order_guest_memory(&mut code, bytes);
        }
        return Ok(code);
    }
    with_guest!(C => {
        microlift::core::lift_to_code::<<C as Guest>::Isa>(bytes, ip, config)
    })
}

/// Lift guest code to one function, for a reader of its IR.
pub fn lift_to_function(
    bytes: &[u8],
    ip: u64,
    config: microlift::core::LifterConfig,
) -> microlift::Result<cranelift_codegen::ir::Function> {
    with_guest!(C => microlift::core::lift_to_function::<<C as Guest>::Isa>(bytes, ip, config))
}

/// The environment variables this module reads.
pub const CPU_PROFILE_ENV: &str = "ROSEMARY_CPU_PROFILE";
pub const OPT_ENV: &str = "ROSEMARY_JIT_OPT";
pub const VERIFY_ENV: &str = "ROSEMARY_JIT_VERIFY";
pub const DEAD_FLAGS_ENV: &str = "ROSEMARY_DEAD_FLAGS";
/// Whether guest memory accesses are fenced to keep x86 store order. See [`total_store_order`].
pub const TSO_ENV: &str = "ROSEMARY_TSO";
/// Who provides `MXCSR` for guest SSE. See [`fp_environment`].
pub const FP_ENVIRONMENT_ENV: &str = "ROSEMARY_FP_ENVIRONMENT";
/// Which guest floating-point modes host code is left with. See [`skipped_fp_resets`].
pub const SKIP_FP_RESET_ENV: &str = "ROSEMARY_UNSAFE_SKIP_FP_RESET";
/// Turns [`block_linking`] off. Named for what setting it does, since the
/// feature itself is on by default.
pub const NO_BLOCK_LINK_ENV: &str = "ROSEMARY_NO_BLOCK_LINK";
/// Turns [`pinned_link_abi`] off, leaving links resolved by the host.
pub const NO_PINNED_LINK_ENV: &str = "ROSEMARY_NO_PINNED_LINK";
/// Gives each exit site its own link probe instead of sharing one per region.
pub const INLINE_LINK_PROBES_ENV: &str = "ROSEMARY_INLINE_LINK_PROBES";
/// Turns [`link_cells`] off, leaving every exit to the shared table probe.
pub const NO_LINK_CELLS_ENV: &str = "ROSEMARY_NO_LINK_CELLS";
/// Turns [`call_return_stack`] **on**. Off by default; see that function for the
/// measurement that decided it.
pub const CALL_RETURN_ENV: &str = "ROSEMARY_CALL_RETURN";
/// How many frames the per-thread call-return ring holds. A power of two.
pub const CALLRET_FRAMES_ENV: &str = "ROSEMARY_CALLRET_FRAMES";
/// Which addresses a translation is published as linkable at: `entry` (the one
/// the thread entered) or `all` (every resume point). See [`link_publish`].
pub const LINK_PUBLISH_ENV: &str = "ROSEMARY_LINK_PUBLISH";
/// Turns [`host_call_frames`] **on**. Off by default while it is being measured.
pub const HOST_FRAMES_ENV: &str = "ROSEMARY_HOST_FRAMES";
/// Turns [`side_stack`] **on**. Off by default while it is being measured.
pub const SIDE_STACK_ENV: &str = "ROSEMARY_SIDE_STACK";
/// Turns [`fault_states`] off.
pub const NO_FAULT_STATES_ENV: &str = "ROSEMARY_NO_FAULT_STATES";
/// `0` turns [`direct_entries`] off.
pub const DIRECT_ENTRIES_ENV: &str = "ROSEMARY_DIRECT_ENTRIES";
/// How many instructions an entry's function may share with the region's others.
pub const DIRECT_ENTRIES_SHARED_ENV: &str = "ROSEMARY_DIRECT_ENTRIES_SHARED";
/// How deep guest calls may nest as host frames.
pub const HOST_FRAME_DEPTH_ENV: &str = "ROSEMARY_HOST_FRAME_DEPTH";
/// Replaces the pinned register set: a comma-separated list of x86-64 register
/// names, e.g. `ROSEMARY_PINNED_REGS=rsp,rax,rdi,rsi,rbp`. `flags` adds the guest
/// flags, carried as the operation that last wrote them.
pub const PINNED_REGS_ENV: &str = "ROSEMARY_PINNED_REGS";
/// Leaves the guest flags out of the default pinned set, so links carry them in
/// the context. Named for what setting it does, since lazy flags are on by default.
pub const NO_LAZY_FLAGS_ENV: &str = "ROSEMARY_NO_LAZY_FLAGS";
/// Turns [`tiered`] compilation off.
pub const NO_JIT_TIERS_ENV: &str = "ROSEMARY_NO_JIT_TIERS";
/// Which register allocator Cranelift runs: `backtracking` or `single_pass`.
/// See [`OptLevel::regalloc`].
pub const REGALLOC_ENV: &str = "ROSEMARY_REGALLOC";

/// What to ask of the JIT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OptLevel {
    /// `none` - emit what the lifter produced, unoptimised.
    ///
    /// Slowest by a wide margin. It is here as a bisection tool.
    None,
    /// `fast` - Cranelift's `opt_level=none` and single-pass register allocation,
    /// plus host-specific choices.
    ///
    /// Compiles about twice as fast as `all`, for code that runs about half as fast.
    /// Every region starts here when [`tiered`] compilation is on, and the regions
    /// worth it are recompiled at the level asked for.
    Fast,
    /// `speed` - Cranelift's `opt_level=speed`.
    Speed,
    /// `all` - `speed`, plus host-specific choices. The default.
    #[default]
    All,
}

impl OptLevel {
    /// Parse an `ROSEMARY_JIT_OPT` value. Case- and whitespace-insensitive.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Some(OptLevel::None),
            "fast" => Some(OptLevel::Fast),
            "speed" => Some(OptLevel::Speed),
            "all" => Some(OptLevel::All),
            _ => None,
        }
    }

    /// The name of this level, as it is written in the environment.
    pub fn as_str(self) -> &'static str {
        match self {
            OptLevel::None => "none",
            OptLevel::Fast => "fast",
            OptLevel::Speed => "speed",
            OptLevel::All => "all",
        }
    }

    /// The Cranelift `opt_level` setting this level maps to.
    ///
    /// `All` deliberately maps to `speed` and not `speed_and_size`.
    fn cranelift_opt_level(self) -> &'static str {
        match self {
            OptLevel::None | OptLevel::Fast => "none",
            OptLevel::Speed | OptLevel::All => "speed",
        }
    }

    /// Whether host-specific lift decisions are allowed at this level.
    pub fn host_specific(self) -> bool {
        matches!(self, OptLevel::Fast | OptLevel::All)
    }

    /// The register allocator this level runs, unless `ROSEMARY_REGALLOC` names
    /// one. `None` leaves Cranelift's own default, which is the point of `none`.
    ///
    /// `single_pass` only pairs with an unoptimised function: after the mid-end has
    /// merged and hoisted values, their live ranges are long enough that it spills
    /// most of them, and measured code ran half as fast as at `all`.
    fn regalloc(self) -> Option<&'static str> {
        match self {
            OptLevel::None => None,
            OptLevel::Fast => Some(regalloc_override().unwrap_or("single_pass")),
            OptLevel::Speed | OptLevel::All => Some(regalloc_override().unwrap_or("backtracking")),
        }
    }

    /// The Cranelift flags to build a backend with.
    pub fn flags(self) -> settings::Flags {
        settings::Flags::new(self.builder())
    }

    /// [`flags`](Self::flags) for guest regions, which load every host reference
    /// from a GOT entry so the same code can run from the JIT or a cache file.
    pub fn region_flags(self) -> settings::Flags {
        let mut builder = self.builder();
        builder
            .set("is_pic", "true")
            .expect("cranelift accepts its own is_pic values");
        fp_environment().configure(&mut builder);
        settings::Flags::new(builder)
    }

    fn builder(self) -> settings::Builder {
        let mut builder = settings::builder();
        // The only way this fails is a setting Cranelift does not have or a
        // value it does not accept, both of which are fixed constants above.
        builder
            .set("opt_level", self.cranelift_opt_level())
            .expect("cranelift accepts its own opt_level values");
        // Set at every level rather than inside the `Speed | All` arm below,
        // because it is not an optimisation setting.
        builder
            .set("enable_verifier", if verify() { "true" } else { "false" })
            .expect("cranelift accepts its own enable_verifier values");
        // We don't process this, so enabling it just wastes cycles.
        builder
            .set("machine_code_cfg_info", "false")
            .expect("failed to turn off machine code cfg info");
        // These aren't necessary since the guest shares our entire address space anyway.
        builder
            .set("enable_heap_access_spectre_mitigation", "false")
            .expect("failed to turn off heap access pass");
        builder
            .set("enable_table_access_spectre_mitigation", "false")
            .expect("failed to turn off table access pass");
        // Not a choice: the x64 backend refuses to emit a `tail` call without
        // one, and every block-linked jump this runtime lifts is a tail call.
        // The aarch64 backend builds the frame record either way, so this is
        // gated rather than set unconditionally only to leave that side alone.
        #[cfg(target_arch = "x86_64")]
        builder
            .set("preserve_frame_pointers", "true")
            .expect("cranelift accepts its own preserve_frame_pointers values");
        // Regions keep the side stack's top in it.
        if side_stack().is_some() {
            builder
                .set("enable_pinned_reg", "true")
                .expect("cranelift accepts its own enable_pinned_reg values");
        }
        if matches!(self, OptLevel::Speed | OptLevel::All) {
            builder
                .set("enable_alias_analysis", "true")
                .expect("couldn't enable alias analysis");
        }
        if let Some(algorithm) = self.regalloc() {
            builder
                .set("regalloc_algorithm", algorithm)
                .expect("couldn't set the regalloc algorithm");
        }
        builder
    }

    /// The ISA-specific `(name, value)` pairs to build a backend with.
    pub fn isa_settings(self) -> Vec<(&'static str, &'static str)> {
        match self {
            OptLevel::None => TUNABLE_FEATURES.iter().map(|&f| (f, "false")).collect(),
            OptLevel::Speed => Vec::new(),
            OptLevel::Fast | OptLevel::All => host_features(),
        }
    }
}

/// The host target features this crate has an opinion about.
///
/// Deliberately the tuning half of the ISA settings and nothing else; see
/// [`OptLevel::isa_settings`] for what is left out and why.
#[cfg(target_arch = "x86_64")]
const TUNABLE_FEATURES: &[&str] = &[
    "has_sse3",
    "has_ssse3",
    "has_sse41",
    "has_sse42",
    "has_popcnt",
    "has_lzcnt",
    "has_bmi1",
    "has_bmi2",
    "has_avx",
    "has_avx2",
    "has_fma",
    "has_avx512f",
    "has_avx512vl",
    "has_avx512dq",
    "has_avx512bitalg",
    "has_avx512vbmi",
];

/// The host target features this crate has an opinion about.
#[cfg(target_arch = "aarch64")]
const TUNABLE_FEATURES: &[&str] = &["has_lse", "has_fp16", "has_dotprod", "has_i8mm"];

/// The host target features this crate has an opinion about.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const TUNABLE_FEATURES: &[&str] = &[];

/// [`TUNABLE_FEATURES`], each paired with whether this CPU has it.
fn host_features() -> Vec<(&'static str, &'static str)> {
    /// Both spellings Cranelift accepts for a boolean setting.
    fn value(present: bool) -> &'static str {
        if present { "true" } else { "false" }
    }

    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::is_x86_feature_detected as has;
        vec![
            ("has_sse3", value(has!("sse3"))),
            ("has_ssse3", value(has!("ssse3"))),
            ("has_sse41", value(has!("sse4.1"))),
            ("has_sse42", value(has!("sse4.2"))),
            ("has_popcnt", value(has!("popcnt"))),
            ("has_lzcnt", value(has!("lzcnt"))),
            ("has_bmi1", value(has!("bmi1"))),
            ("has_bmi2", value(has!("bmi2"))),
            ("has_avx", value(has!("avx"))),
            ("has_avx2", value(has!("avx2"))),
            ("has_fma", value(has!("fma"))),
            ("has_avx512f", value(has!("avx512f"))),
            ("has_avx512vl", value(has!("avx512vl"))),
            ("has_avx512dq", value(has!("avx512dq"))),
            ("has_avx512bitalg", value(has!("avx512bitalg"))),
            ("has_avx512vbmi", value(has!("avx512vbmi"))),
        ]
    }
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::is_aarch64_feature_detected as has;
        vec![
            ("has_lse", value(has!("lse"))),
            ("has_fp16", value(has!("fp16"))),
            ("has_dotprod", value(has!("dotprod"))),
            ("has_i8mm", value(has!("i8mm"))),
        ]
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = value(false);
        Vec::new()
    }
}

/// The opcodes beyond those of its family that [`host_features`] let the host lower, for the
/// guests that need them.
pub fn isa_features() -> IsaFeatures {
    let mut features = IsaFeatures::none();
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::is_x86_feature_detected as has;
        features.arm_nan = has!("avx") && has!("fma");
    }
    features
}

/// The register allocator `ROSEMARY_REGALLOC` asks for, if it names one.
///
/// `backtracking` splits live ranges and produces better code;
/// `single_pass` produces more spills and moves but is far cheaper to run. The
/// difference is not academic here: on a Subnautica profile, regalloc2's
/// backtracking allocator was around 18% of the whole runtime's time during the
/// two minutes the title screen takes to appear, and this runtime compiles a
/// great many regions it then enters only a handful of times.
///
/// A knob rather than a decision, because the two ends of that trade are the load
/// time and the frame rate and only a measurement says which one a given program
/// is short of.
fn regalloc_override() -> Option<&'static str> {
    #[dynamic]
    static ALGORITHM: Option<&'static str> = match std::env::var(REGALLOC_ENV) {
        Err(_) => None,
        Ok(value) => match value.trim() {
            "backtracking" => Some("backtracking"),
            "single_pass" => Some("single_pass"),
            other => {
                eprintln!(
                    "rosemary: {REGALLOC_ENV}={other:?} is not one of backtracking, \
                     single_pass; using the level's own"
                );
                None
            }
        },
    };
    *ALGORITHM
}

/// The level this run is using.
pub fn opt_level() -> OptLevel {
    #[dynamic]
    static LEVEL: OptLevel = match std::env::var(OPT_ENV) {
        Err(_) => OptLevel::default(),
        Ok(value) => OptLevel::parse(&value).unwrap_or_else(|| {
            // Not fatal, but not silent either: a typo'd level that quietly
            // fell back would look like the level had no effect.
            eprintln!(
                "rosemary: {OPT_ENV}={value:?} is not one of none, fast, speed, all; using {}",
                OptLevel::default().as_str()
            );
            OptLevel::default()
        }),
    };
    *LEVEL
}

/// Enable Cranelift IR verification. Defaults to on in debug builds.
pub fn verify() -> bool {
    #[dynamic]
    static VERIFY: bool = match std::env::var(VERIFY_ENV) {
        Err(_) => cfg!(debug_assertions),
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => {
                // Not fatal, but not silent.
                eprintln!(
                    "rosemary: {VERIFY_ENV}={value:?} is not a boolean; using {}",
                    cfg!(debug_assertions)
                );
                cfg!(debug_assertions)
            }
        },
    };
    *VERIFY
}

/// Whether guest memory accesses are fenced to keep x86's total store order.
///
/// Only where the guest needs the order and the CPU does not keep it for us. See
/// [`hardware_total_store_order`].
pub fn total_store_order() -> bool {
    guest_needs_total_store_order() && !hardware_total_store_order()
}

/// Keep what the host has loaded ahead of every access the guest is about to make, which
/// `tso::order_guest_memory` leaves to whoever enters its code. The guest's own stores
/// wait for the host's.
#[inline(always)]
pub(crate) fn order_host_loads() {
    #[cfg(target_arch = "aarch64")]
    {
        #[dynamic(lazy)]
        static NEEDED: bool = total_store_order();
        if *NEEDED {
            // SAFETY: a barrier.
            unsafe { core::arch::asm!("dmb ishld", options(nostack, preserves_flags)) };
        }
    }
}

/// Whether every guest thread runs under the CPU's own total store order, which
/// makes the lifter's fences redundant.
///
/// Asked once, by entering the mode on whichever thread asks first; every guest
/// thread then enters it in [`enter_guest_memory_model`]. Lazy so that a native
/// run, which lifts nothing, never pays for the stronger ordering.
pub fn hardware_total_store_order() -> bool {
    #[dynamic(lazy)]
    static ON: bool =
        guest_needs_total_store_order() && starnix::ordering::enter_total_store_order();
    *ON
}

/// Put this thread under the memory model lifted code was compiled for.
///
/// Code lifted without fences on the strength of [`hardware_total_store_order`]
/// races on a thread the host left weakly ordered, so failing here is fatal.
pub fn enter_guest_memory_model() {
    if hardware_total_store_order() {
        assert!(
            starnix::ordering::enter_total_store_order(),
            "the host granted total store order once and refused it on this thread"
        );
    }
}

/// Whether the guest's memory accesses must keep x86's total store order, which an
/// arm64 guest was not compiled to expect.
///
/// On by default wherever the host is not x86: without it, lock-free guest code that
/// publishes with plain stores (Unity's job queues, Mono's class setup) races on a
/// weakly ordered host, which is how a loading screen ends up waiting on a job no
/// thread holds.
fn guest_needs_total_store_order() -> bool {
    #[dynamic]
    static ON: bool = {
        let default = !cfg!(any(target_arch = "x86", target_arch = "x86_64"));
        match std::env::var(TSO_ENV) {
            Err(_) => default,
            Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => {
                    eprintln!("rosemary: {TSO_ENV}={value:?} is not a boolean; using {default}");
                    default
                }
            },
        }
    };
    guest::arch() == Arch::X86_64 && *ON
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CpuProfile {
    Safe,
    Performance,
}

impl CpuProfile {
    fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "safe" => Self::Safe,
            "performance" => Self::Performance,
            _ => {
                eprintln!("rosemary: unknown {CPU_PROFILE_ENV}={value:?}; using safe");
                Self::Safe
            }
        }
    }

    fn fp_environment(self, asked: Option<&str>, host: FpEnvironment) -> FpEnvironment {
        match (self, asked) {
            (Self::Performance, None) => host,
            _ => choose_fp_environment(asked, host),
        }
    }

    fn skipped_fp_resets(self, asked: Option<&str>) -> Vec<Optimization> {
        parse_skipped_fp_resets(asked.unwrap_or(match self {
            Self::Safe => "",
            Self::Performance => "mxcsr,afp",
        }))
    }
}

#[dynamic(lazy)]
static CPU_PROFILE: CpuProfile =
    CpuProfile::parse(&std::env::var(CPU_PROFILE_ENV).unwrap_or_default());

/// Who provides the guest's rounding and flush modes and exception flags for SSE:
/// the host's own `FPCR` and `FPSR` where it has them.
///
/// Only guest regions are lifted and compiled for it. Host code the JIT makes, such
/// as a host->guest thunk, runs in the host's environment.
#[inline(always)]
pub fn fp_environment() -> FpEnvironment {
    #[dynamic(lazy)]
    static ENVIRONMENT: FpEnvironment = {
        let asked = std::env::var(FP_ENVIRONMENT_ENV).ok();
        let host = supported_fp_environment(guest::arch(), FpEnvironment::host());
        CPU_PROFILE.fp_environment(asked.as_deref(), host)
    };
    *ENVIRONMENT
}

/// The best environment Rosemary can run a `guest` in, on a host whose best is `host`.
fn supported_fp_environment(guest: Arch, host: FpEnvironment) -> FpEnvironment {
    match (guest, host) {
        // `starnix::fp` and fault recovery keep the host's flags apart from the guest's
        // only in `FPSR`, and `MXCSR` cannot stand in for an arm64 guest's registers.
        (_, FpEnvironment::NativeMxcsr) => FpEnvironment::Emulated,
        // `FEAT_AFP` makes the host's modes more like x86's, which is no use to an
        // arm64 guest: those are its modes already.
        (Arch::Arm64, FpEnvironment::Native { .. }) => FpEnvironment::Native { afp: false },
        (_, host) => host,
    }
}

/// The environment `asked` names, on a host whose best is `host`.
fn choose_fp_environment(asked: Option<&str>, host: FpEnvironment) -> FpEnvironment {
    let native = match host.is_native() {
        true => FpEnvironment::Native { afp: false },
        false => FpEnvironment::Emulated,
    };
    let Some(asked) = asked else {
        return native;
    };
    match asked.trim().to_ascii_lowercase().as_str() {
        "emulated" => FpEnvironment::Emulated,
        "native" if host.is_native() => native,
        "afp" if host.uses_afp() => host,
        "native" | "afp" => {
            eprintln!(
                "rosemary: {FP_ENVIRONMENT_ENV}={asked:?} needs a CPU feature this host lacks"
            );
            native
        }
        _ => {
            eprintln!(
                "rosemary: {FP_ENVIRONMENT_ENV}={asked:?} is not `emulated`, `native` or `afp`"
            );
            native
        }
    }
}

/// The resets of the host's floating-point modes this run leaves out, which lets the
/// guest's modes change what host code computes.
pub fn skipped_fp_resets() -> &'static [Optimization] {
    #[dynamic(lazy)]
    static SKIPPED: Vec<Optimization> =
        CPU_PROFILE.skipped_fp_resets(std::env::var(SKIP_FP_RESET_ENV).ok().as_deref());
    &SKIPPED
}

fn parse_skipped_fp_resets(asked: &str) -> Vec<Optimization> {
    let mut skipped = Vec::new();
    for name in asked
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        match name.to_ascii_lowercase().as_str() {
            "mxcsr" => skipped.push(Optimization::UnsafeSkipMxcsrReset),
            "afp" => skipped.push(Optimization::UnsafeSkipAfpReset),
            _ => eprintln!("rosemary: {SKIP_FP_RESET_ENV}: {name:?} is not `mxcsr` or `afp`"),
        }
    }
    skipped
}

/// Whether microlift is asked to skip the IR for flag writes nothing reads.
pub fn eliminate_dead_flags() -> bool {
    #[dynamic]
    static ON: bool = match std::env::var(DEAD_FLAGS_ENV) {
        Err(_) => false,
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => {
                eprintln!("rosemary: {DEAD_FLAGS_ENV}={value:?} is not a boolean; using false");
                false
            }
        },
    };
    *ON
}

/// Whether a translated region may resolve its own successor rather than returning to
/// the run loop for it - microlift's `LifterConfig::block_link`.
pub fn block_linking() -> bool {
    #[dynamic]
    static ON: bool = match std::env::var(NO_BLOCK_LINK_ENV) {
        Err(_) => true,
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => false,
            "0" | "false" | "no" | "off" | "" => true,
            _ => {
                eprintln!(
                    "rosemary: {NO_BLOCK_LINK_ENV}={value:?} is not a boolean; linking stays on"
                );
                true
            }
        },
    };
    *ON
}

/// Whether each exit site has its own probe. Off by default.
pub fn inline_link_probes() -> bool {
    #[dynamic]
    static ON: bool = !boolean_env(INLINE_LINK_PROBES_ENV, false, "probes stay shared");
    *ON
}

/// Whether a known destination gets its own link cell.
pub fn link_cells() -> bool {
    #[dynamic]
    static ON: bool = block_linking() && boolean_env(NO_LINK_CELLS_ENV, false, "cells stay on");
    *ON
}

/// Configure the call-return ring. Disabled by default.
pub fn call_return_stack() -> Option<CallRetConfig> {
    #[dynamic]
    static CONFIG: Option<CallRetConfig> = {
        if !link_cells() || !switch(CALL_RETURN_ENV, false) {
            return None;
        }
        Some(CallRetConfig::new(callret_frames()))
    };
    *CONFIG
}

/// Whether the knob `name` is on: what it is set to, or `unset` if it is not set.
///
/// The inverse of [`boolean_env`], which reads a `NO_`-prefixed variable and is
/// therefore false when set. A knob named for what it turns on needs the other sense, and
/// spelling it as `!boolean_env(..)` reads as a double negative at every call site.
fn switch(name: &str, unset: bool) -> bool {
    match std::env::var(name) {
        Err(_) => unset,
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" | "" => false,
            _ => {
                let state = if unset { "on" } else { "off" };
                eprintln!("rosemary: {name}={value:?} is not a boolean; leaving it {state}");
                unset
            }
        },
    }
}

/// How much of a translation a thread declares linkable when it enters one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LinkPublish {
    /// Only the address this thread entered at.
    Entry,
    /// Every address the region can be entered at.
    All,
}

/// Which of the two this run uses. `All` unless [`LINK_PUBLISH_ENV`] says `entry`.
pub fn link_publish() -> LinkPublish {
    #[dynamic]
    static CHOICE: LinkPublish = {
        match std::env::var(LINK_PUBLISH_ENV) {
            Ok(v) if v.trim().eq_ignore_ascii_case("entry") => LinkPublish::Entry,
            Ok(v) if v.trim().eq_ignore_ascii_case("all") => LinkPublish::All,
            Ok(v) => {
                eprintln!(
                    "rosemary: {LINK_PUBLISH_ENV}={v:?} is not `entry` or `all`; using `all`"
                );
                LinkPublish::All
            }
            Err(_) => LinkPublish::All,
        }
    };
    *CHOICE
}

/// Nest a guest `CALL`/`RET` pair as a real host call and return
pub fn host_call_frames() -> Option<HostFrameConfig> {
    #[dynamic]
    static CONFIG: Option<HostFrameConfig> = {
        // Cells first: the callee's address comes from one.
        if !link_cells() || !switch(HOST_FRAMES_ENV, false) {
            return None;
        }
        Some(HostFrameConfig::new(host_frame_depth()))
    };
    *CONFIG
}

/// How many calls deep a thread's returns are predicted before the oldest are forgotten.
/// A power of two. A pair is 16 bytes.
const SIDE_STACK_PAIRS: u32 = 4096;

/// Predict guest returns with the host's own predictor. Microlift implements it only for
/// aarch64. Takes the place of [`call_return_stack`] and [`host_call_frames`].
pub fn side_stack() -> Option<SideStackConfig> {
    #[dynamic]
    static CONFIG: Option<SideStackConfig> = (cfg!(target_arch = "aarch64")
        && link_cells()
        && switch(SIDE_STACK_ENV, false))
    .then(|| SideStackConfig::new(SIDE_STACK_PAIRS).counting_returns(crate::stats::enabled()));
    *CONFIG
}

/// Record where the guest's registers are at every instruction that can fault, so a fault
/// in translated code can reach the guest's own handler. See [`crate::recover`].
pub fn fault_states() -> bool {
    #[dynamic]
    static ON: bool = !switch(NO_FAULT_STATES_ENV, false);
    *ON
}

/// Compile a region as one function per entry, so a link to an address runs only the
/// code that address reaches. On unless [`DIRECT_ENTRIES_ENV`] turns it off.
pub fn direct_entries() -> Option<SplitConfig> {
    // Not before `main`, which is what says what the guest is.
    #[dynamic(lazy)]
    static CONFIG: Option<SplitConfig> = {
        switch(DIRECT_ENTRIES_ENV, true).then(|| SplitConfig {
            max_shared: direct_entries_shared(),
        })
    };
    *CONFIG
}

/// The most instructions a function made for one entry may share with the others, unless
/// [`DIRECT_ENTRIES_SHARED_ENV`] says otherwise.
///
/// arm64 code gains from longer copies where x86-64 code, which has more accesses to
/// memory to repeat, loses as often as it gains.
fn default_direct_entries_shared() -> u32 {
    match guest::arch() {
        Arch::X86_64 => 16,
        Arch::Arm64 => 64,
    }
}

/// The limit this run uses. Zero is meaningful: entries that share nothing still split.
fn direct_entries_shared() -> u32 {
    let default = default_direct_entries_shared();
    let Ok(value) = std::env::var(DIRECT_ENTRIES_SHARED_ENV) else {
        return default;
    };
    value.trim().parse().unwrap_or_else(|_| {
        eprintln!(
            "rosemary: {DIRECT_ENTRIES_SHARED_ENV}={value:?} is not an instruction count; \
             using {default}"
        );
        default
    })
}

/// How deep guest calls may nest as host frames.
///
/// 256 against an 8 MiB main thread stack: a region's frame is small, but the
/// guest's own recursion is unbounded and this is what stops it becoming the
/// host's.
pub const HOST_FRAME_DEPTH: u32 = 256;

/// The ceiling this run uses.
fn host_frame_depth() -> u32 {
    let Ok(value) = std::env::var(HOST_FRAME_DEPTH_ENV) else {
        return HOST_FRAME_DEPTH;
    };
    match value.trim().parse::<u32>() {
        // Zero would make every call take the fallback, which is what leaving
        // the feature off already does, so it is refused here where the variable
        // that caused it can be named.
        Ok(depth) if depth > 0 => depth,
        _ => {
            eprintln!(
                "rosemary: {HOST_FRAME_DEPTH_ENV}={value:?} is not a positive \
                 integer; using {HOST_FRAME_DEPTH}"
            );
            HOST_FRAME_DEPTH
        }
    }
}

/// How deep the call-return ring is, unless [`CALLRET_FRAMES_ENV`] says otherwise.
///
/// 1024 frames is 16 KiB a thread, against a call depth that a program which is not
/// recursing spends its life in the low tens.
pub const CALLRET_FRAMES: u32 = 1024;

/// The frame count this run uses.
fn callret_frames() -> u32 {
    let Ok(value) = std::env::var(CALLRET_FRAMES_ENV) else {
        return CALLRET_FRAMES;
    };
    match value.trim().parse::<u32>() {
        // A non-power-of-two would panic inside `CallRetConfig::new`, and a
        // zero-frame ring is a mask of `-1`. Both are refused here, where the
        // variable that caused it can be named.
        Ok(frames) if frames.is_power_of_two() => frames,
        _ => {
            eprintln!(
                "rosemary: {CALLRET_FRAMES_ENV}={value:?} is not a power of two; \
                 using {CALLRET_FRAMES}"
            );
            CALLRET_FRAMES
        }
    }
}

/// Which guest registers this runtime keeps in **host registers** across a link, or
/// `None` to resolve links through the host as before.
///
/// **The set is a policy, and it is deliberately overridable.** By default it is every
/// integer register the host's pinned convention carries ([`default_pinned_abi`]): all
/// sixteen on aarch64, plus the guest flags as the last flag-writing operation when
/// the host has room for them too. AArch64 vector mode also pins all XMMs lazily
/// so scalar host imports can leave them in the context across links.
pub fn pinned_link_abi() -> Option<PinnedAbi> {
    // Not before `main`, which is what says what the guest is.
    #[dynamic(lazy)]
    static ABI: Option<PinnedAbi> = {
        if !boolean_env(NO_PINNED_LINK_ENV, false, "pinned links stay on") {
            return None;
        }
        let abi = match std::env::var(PINNED_REGS_ENV) {
            Err(_) => default_pinned_abi(),
            Ok(list) => match parse_pinned_regs(&list) {
                Some(abi) => abi,
                None => return None,
            },
        };
        // A slot past the host's budget is not an error in microlift - it is a
        // stack slot, which is slower than leaving the register in the context
        // and invisible in anything but a profile. So it is an error here.
        if let Err(e) = abi.check_host_budget() {
            eprintln!("rosemary: {e}; pinned links are off");
            return None;
        }
        Some(abi)
    };
    *ABI
}

/// What of a guest's registers can be pinned.
struct Pins {
    /// Integer registers and their names, most worth pinning first.
    ///
    /// Order matters because the list is cut to fit the host: an x86-64 host passes
    /// eleven integer values under the pinned convention and an aarch64 one twenty-two,
    /// both counting the context pointer, so an x86-64 host keeps only the front ten.
    integers: &'static [(&'static str, PinnedReg)],
    /// The last flag-writing operation, which takes all three slots or none.
    flags: [PinnedReg; 3],
    /// How many of [`Pins::integers`] are worth more than the flags.
    before_flags: usize,
    /// What a vector register's name starts with.
    vector: &'static str,
}

/// Lazy vector links carry this many, from the first.
const LAZY_VECTORS: u16 = 16;

/// The front five are the set this ran with when aarch64 could carry no more.
/// The rest are in the order x86-64 code uses them: the SysV argument registers,
/// then the scratch ones, then the callee-saved.
const X86_64_PINS: Pins = {
    use x86_64::pin;
    Pins {
        integers: &[
            ("rsp", pin::RSP),
            ("rdi", pin::RDI),
            ("rax", pin::RAX),
            ("rbp", pin::RBP),
            ("rsi", pin::RSI),
            ("rdx", pin::RDX),
            ("rcx", pin::RCX),
            ("rbx", pin::RBX),
            ("r8", pin::R8),
            ("r9", pin::R9),
            ("r10", pin::R10),
            ("r11", pin::R11),
            ("r12", pin::R12),
            ("r13", pin::R13),
            ("r14", pin::R14),
            ("r15", pin::R15),
        ],
        flags: pin::LAZY_FLAGS,
        // A register left in the context costs a load per link, the flags a decode only
        // where they are read.
        before_flags: 16,
        vector: "xmm",
    }
};

/// The stack, the first arguments and the frame, then the argument, callee-saved and
/// scratch registers compilers hand out first. Measured on awk, perl, zsh and bash.
const ARM64_PINS: Pins = {
    const fn x(n: u16) -> PinnedReg {
        PinnedReg::gpr(n)
    }
    Pins {
        integers: &[
            ("sp", aarch64::pin::SP),
            ("x0", x(0)),
            ("x1", x(1)),
            ("x8", x(8)),
            ("x30", aarch64::pin::LR),
            ("x29", x(29)),
            ("x2", x(2)),
            ("x3", x(3)),
            ("x19", x(19)),
            ("x20", x(20)),
            ("x9", x(9)),
            ("x4", x(4)),
            ("x21", x(21)),
            ("x22", x(22)),
            ("x10", x(10)),
            ("x23", x(23)),
            ("x24", x(24)),
            ("x5", x(5)),
            ("x11", x(11)),
            ("x6", x(6)),
            ("x7", x(7)),
            ("x12", x(12)),
            ("x13", x(13)),
            ("x14", x(14)),
            ("x15", x(15)),
            ("x16", x(16)),
            ("x17", x(17)),
            ("x25", x(25)),
            ("x26", x(26)),
            ("x27", x(27)),
            ("x28", x(28)),
        ],
        flags: aarch64::pin::LAZY_FLAGS,
        // Unlike x86-64 code, arm64 code rarely has all its registers live, and most
        // regions end in a compare and branch.
        before_flags: 17,
        vector: "v",
    }
};

fn pins() -> &'static Pins {
    match guest::arch() {
        Arch::X86_64 => &X86_64_PINS,
        Arch::Arm64 => &ARM64_PINS,
    }
}

/// As much of [`Pins::integers`] as this host can carry in registers.
///
/// A slot past the host's budget is a *stack* slot in microlift - correct, and
/// slower than leaving the register in the context - so the default takes what
/// fits rather than asking for a fixed count and being quietly demoted. A host
/// whose budget microlift does not record gets the five this ran with before the
/// budget was widened, which is the conservative answer rather than a guess.
fn default_pinned_abi() -> PinnedAbi {
    const FALLBACK: usize = 5;
    let slots = match microlift::core::pin::RegisterBudget::for_arch(
        microlift::target_lexicon::Triple::host().architecture,
    ) {
        // The context pointer is a slot too, and it is the one nobody counts. Lazy vectors
        // take another, to say where the bank is.
        Some(budget) => (budget.gpr as usize).saturating_sub(1 + usize::from(lazy_xmm_links())),
        None => FALLBACK,
    };
    let pins = pins();
    let lazy_flags = slots >= pins.before_flags + pins.flags.len()
        && boolean_env(NO_LAZY_FLAGS_ENV, false, "lazy flags stay on");
    let flags: &[PinnedReg] = if lazy_flags { &pins.flags } else { &[] };
    let abi = pins
        .integers
        .iter()
        .take(slots - flags.len())
        .fold(PinnedAbi::new(), |abi, &(_, reg)| abi.with(reg))
        .with_all(flags.iter().copied());
    if lazy_xmm_links() {
        abi.with_all((0..LAZY_VECTORS).map(PinnedReg::vector))
            .with_lazy_vectors()
    } else {
        abi
    }
}

fn lazy_xmm_links() -> bool {
    cfg!(target_arch = "aarch64")
        && crate::program::use_vector_xmm()
        && host_call_frames().is_none()
}

/// Parse a `ROSEMARY_PINNED_REGS` list.
fn parse_pinned_regs(list: &str) -> Option<PinnedAbi> {
    let pins = pins();
    let vector = |name: &str| {
        let n = name.strip_prefix(pins.vector)?.parse::<u16>().ok()?;
        (n < LAZY_VECTORS).then_some(PinnedReg::vector(n))
    };
    let mut abi = PinnedAbi::new();
    for name in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let lower = name.to_ascii_lowercase();
        let integer = pins.integers.iter().find(|(known, _)| *known == lower);
        // All three slots or none; microlift turns pinning off for a subset.
        let flags = (lower == "flags").then_some(pins.flags[0]);
        let Some(reg) = integer.map(|&(_, reg)| reg).or(flags).or(vector(&lower)) else {
            eprintln!(
                "rosemary: {PINNED_REGS_ENV} names {name:?}, which is not a register of the \
                 guest's that can be pinned; pinned links are off"
            );
            return None;
        };
        if abi.contains(reg) {
            eprintln!("rosemary: {PINNED_REGS_ENV} names {name} twice; pinned links are off");
            return None;
        }
        abi = match reg == pins.flags[0] {
            true => abi.with_all(pins.flags),
            false => abi.with(reg),
        };
    }
    // An XMM slot is one value only under `use_vector_xmm`; in the scalar
    // representation it is two variables and microlift turns pinning off for the
    // whole lift rather than pin half a register. Refusing here says so, instead
    // of silently producing a run with no pinned links at all.
    if abi.count(microlift::core::pin::RegClass::Vector) > 0 && !crate::program::use_vector_xmm() {
        eprintln!(
            "rosemary: {PINNED_REGS_ENV} names an XMM register, which needs the vector \
             XMM representation this run is not using; pinned links are off"
        );
        return None;
    }
    if lazy_xmm_links()
        && abi
            .slots()
            .iter()
            .filter(|r| r.class == microlift::core::pin::RegClass::Vector)
            .copied()
            .eq((0..LAZY_VECTORS).map(PinnedReg::vector))
    {
        abi = abi.with_lazy_vectors();
    }
    (!abi.is_empty()).then_some(abi)
}

/// Read a boolean environment variable that *disables* something, returning
/// whether the thing stays on.
fn boolean_env(name: &str, unset: bool, on_bad_value: &str) -> bool {
    match std::env::var(name) {
        Err(_) => !unset,
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => false,
            "0" | "false" | "no" | "off" | "" => true,
            _ => {
                eprintln!("rosemary: {name}={value:?} is not a boolean; {on_bad_value}");
                true
            }
        },
    }
}

/// Every knob this module reads, as the run uses it.
///
/// Part of a code cache's configuration key. Most already reach the lifter config or
/// the ISA flags; all of them are listed so none can be forgotten.
pub fn knobs() -> String {
    format!(
        "opt={} verify={} tso={} dead_flags={} block_link={} inline_probes={} cells={} \
         call_return={:?} publish={:?} host_frames={:?} side_stack={:?} direct_entries={:?} pinned={:?} regalloc={} \
         fp_environment={:?} skipped_fp_resets={:?}",
        opt_level().as_str(),
        verify(),
        total_store_order(),
        eliminate_dead_flags(),
        block_linking(),
        inline_link_probes(),
        link_cells(),
        call_return_stack(),
        link_publish(),
        host_call_frames(),
        side_stack(),
        direct_entries(),
        pinned_link_abi(),
        opt_level().regalloc().unwrap_or("default"),
        fp_environment(),
        skipped_fp_resets(),
    )
}

/// Whether regions are compiled at [`OptLevel::Fast`] first and recompiled at
/// [`opt_level`] on a worker, rather than compiled at `opt_level` from the start.
///
/// A cold start waits on the JIT: Roblox spends nearly nine tenths of its main
/// thread's start-up compiling at `all`, a third of that in regalloc2's backtracking
/// allocator, and most regions it compiles run a handful of times. Only a level that
/// optimises has anything to gain, so `fast` and `none` are never tiered.
pub fn tiered() -> bool {
    #[dynamic]
    static TIERED: bool = matches!(opt_level(), OptLevel::Speed | OptLevel::All)
        && boolean_env(NO_JIT_TIERS_ENV, false, "tiered compilation stays on");
    *TIERED
}

/// The Cranelift flags every backend in this process is built with.
pub fn flags() -> settings::Flags {
    #[dynamic]
    static FLAGS: settings::Flags = opt_level().flags();
    FLAGS.clone()
}

/// The ISA settings every backend in this process is built with.
pub fn isa_settings() -> &'static [(&'static str, &'static str)] {
    #[dynamic]
    static SETTINGS: Vec<(&'static str, &'static str)> = opt_level().isa_settings();
    &SETTINGS
}

/// A JIT backend configured for this run.
///
/// ## Why it holds an `errno` guard
///
/// Compiling runs *on a guest thread*, between two guest instructions, and `errno` is
/// passthrough - so anything this does to `errno` is something the guest reads as its
/// own.
pub fn backend() -> microlift::Result<CraneliftBackend> {
    let _errno = crate::thread::Errno::now();
    CraneliftBackend::with_flags(flags(), isa_settings())
}

/// The compiler for guest regions at `tier`: position-independent code placed in
/// the arena every region shares. Built once per tier, since building an ISA
/// detects the host's features.
pub fn region_compiler(
    tier: crate::cache::Tier,
) -> microlift::Result<&'static microlift::runtime::jit::JitCompiler> {
    use crate::cache::Tier;
    use microlift::runtime::jit::JitCompiler;
    use std::sync::OnceLock;
    static FINAL: OnceLock<JitCompiler> = OnceLock::new();
    static PROVISIONAL: OnceLock<JitCompiler> = OnceLock::new();
    let (cell, level) = match tier {
        Tier::Final => (&FINAL, opt_level()),
        Tier::Provisional => (&PROVISIONAL, OptLevel::Fast),
    };
    if let Some(compiler) = cell.get() {
        return Ok(compiler);
    }
    let _errno = crate::thread::Errno::now();
    let settings = [isa_settings(), fp_environment().isa_settings()].concat();
    let isa = CraneliftBackend::native_isa(level.region_flags(), &settings)?;
    let _ = cell.set(JitCompiler::new(isa)?);
    Ok(cell.get().expect("just set"))
}

/// The ISA guest regions are compiled for at `tier`.
pub fn region_isa(
    tier: crate::cache::Tier,
) -> microlift::Result<&'static dyn microlift::cranelift_codegen::isa::TargetIsa> {
    Ok(region_compiler(tier)?.isa())
}

/// Every ISA setting the regions' ISA resolved to, host CPU detection included.
///
/// An image compiled offline starts from the bare host triple, which knows no CPU
/// features; naming each setting makes its ISA the one the JIT compiles for.
pub fn resolved_isa_settings() -> microlift::Result<Vec<(&'static str, String)>> {
    Ok(region_isa(crate::cache::Tier::Final)?
        .isa_flags()
        .iter()
        .map(|value| (value.name, value.value_string()))
        .collect())
}

/// How the frontend is told which machine a `Function` is being built for.
///
/// Built from `cranelift-native`, which is where microlift's [`CraneliftBackend`] gets
/// its ISA too, so the function and the backend it is handed to cannot disagree about
/// the machine.
pub fn frontend_config() -> microlift::Result<TargetFrontendConfig> {
    // The same guard, for the same reason and the same call: see [`backend`].
    let _errno = crate::thread::Errno::now();
    let isa = cranelift_native::builder()
        .map_err(|e| MicroliftError::CraneliftError(e.to_string()))?
        .finish(flags())
        .map_err(|e| MicroliftError::CraneliftError(e.to_string()))?;
    Ok(isa.frontend_config())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_never_given_an_environment_it_lacks() {
        use FpEnvironment::{Emulated, Native};
        let (native, afp) = (Native { afp: false }, Native { afp: true });
        for asked in [
            None,
            Some("emulated"),
            Some("native"),
            Some("afp"),
            Some("x87"),
        ] {
            assert_eq!(choose_fp_environment(asked, Emulated), Emulated);
            assert_ne!(choose_fp_environment(asked, native), afp);
        }
        assert_eq!(choose_fp_environment(Some("AFP"), afp), afp);
        assert_eq!(choose_fp_environment(Some("native"), afp), native);
        assert_eq!(choose_fp_environment(Some("emulated"), afp), Emulated);
    }

    #[test]
    fn an_x86_64_host_emulates_the_environment_of_either_guest() {
        for guest in [Arch::X86_64, Arch::Arm64] {
            assert_eq!(
                supported_fp_environment(guest, FpEnvironment::NativeMxcsr),
                FpEnvironment::Emulated
            );
        }
    }

    #[test]
    fn cpu_profiles_supply_only_unset_fp_options() {
        use FpEnvironment::{Emulated, Native};
        use Optimization::{UnsafeSkipAfpReset, UnsafeSkipMxcsrReset};
        let native = Native { afp: false };
        let afp = Native { afp: true };
        let safe = CpuProfile::parse("");
        assert_eq!(CpuProfile::parse("unknown"), safe);
        assert_eq!(safe.fp_environment(None, afp), native);
        assert!(safe.skipped_fp_resets(None).is_empty());

        let performance = CpuProfile::parse("performance");
        for host in [Emulated, native, afp] {
            assert_eq!(performance.fp_environment(None, host), host);
        }
        assert_eq!(performance.fp_environment(Some("native"), afp), native);
        assert_eq!(
            performance.skipped_fp_resets(None),
            [UnsafeSkipMxcsrReset, UnsafeSkipAfpReset]
        );
        assert!(performance.skipped_fp_resets(Some("")).is_empty());
        assert_eq!(
            performance.skipped_fp_resets(Some("afp")),
            [UnsafeSkipAfpReset]
        );
    }

    #[test]
    fn default_xmm_bank_fits_alongside_integer_state() {
        let abi = default_pinned_abi();
        let expected = if lazy_xmm_links() { 16 } else { 0 };
        assert_eq!(abi.count(microlift::core::pin::RegClass::Vector), expected);
        assert_eq!(abi.lazy_vectors(), expected != 0);
        abi.check_host_budget().unwrap();
        let custom = parse_pinned_regs("rsp,rax").unwrap();
        assert!(!custom.lazy_vectors());
        assert_eq!(custom.slots(), &[x86_64::pin::RSP, x86_64::pin::RAX]);
    }

    #[test]
    fn parses_the_documented_names() {
        assert_eq!(OptLevel::parse("none"), Some(OptLevel::None));
        assert_eq!(OptLevel::parse("speed"), Some(OptLevel::Speed));
        assert_eq!(OptLevel::parse(" ALL\n"), Some(OptLevel::All));
        assert_eq!(OptLevel::parse("Fast"), Some(OptLevel::Fast));
        assert_eq!(OptLevel::parse("fastest"), None);
        assert_eq!(OptLevel::parse(""), None);
    }

    #[test]
    fn all_is_the_default_and_fast_is_as_host_specific() {
        assert_eq!(OptLevel::default(), OptLevel::All);
        assert!(OptLevel::Fast.host_specific());
        assert!(OptLevel::All.host_specific());
        assert!(!OptLevel::Speed.host_specific());
        assert!(!OptLevel::None.host_specific());
    }

    /// The flags are what actually reach Cranelift, so assert on them and not
    /// just on the mapping function.
    #[test]
    fn levels_reach_cranelift_as_opt_level() {
        assert!(OptLevel::None.flags().opt_level() == settings::OptLevel::None);
        assert!(OptLevel::Fast.flags().opt_level() == settings::OptLevel::None);
        assert!(OptLevel::Speed.flags().opt_level() == settings::OptLevel::Speed);
        assert!(OptLevel::All.flags().opt_level() == settings::OptLevel::Speed);
    }

    /// The verifier is a property of the build and not of the optimisation
    /// level, so every level has to agree with [`verify`] about it - including
    /// `none`, which is the level a lifting bug is bisected at and therefore the
    /// one it would be worst to stop checking.
    #[test]
    fn the_verifier_is_the_same_answer_at_every_level() {
        for level in [
            OptLevel::None,
            OptLevel::Fast,
            OptLevel::Speed,
            OptLevel::All,
        ] {
            assert_eq!(
                level.flags().enable_verifier(),
                verify(),
                "{} disagrees about the verifier",
                level.as_str()
            );
        }
    }

    /// And with nothing in the environment, that answer is the build profile.
    ///
    /// The whole safety of turning the verifier off in a shipped binary is that the
    /// suite which would catch an invalid lift still runs with it on - so this pins the
    /// coupling rather than leaving it to be read off `flags()`.
    #[test]
    fn the_default_is_the_build_profile() {
        if std::env::var_os(VERIFY_ENV).is_none() {
            assert_eq!(verify(), cfg!(debug_assertions));
        }
    }

    /// A backend has to be constructible at every level, since an unknown ISA flag
    /// combination fails at `finish()` rather than at `set()`.
    #[test]
    fn every_level_builds_a_backend() {
        for level in [
            OptLevel::None,
            OptLevel::Fast,
            OptLevel::Speed,
            OptLevel::All,
        ] {
            assert!(
                CraneliftBackend::with_flags(level.flags(), &level.isa_settings()).is_ok(),
                "{} did not build a backend",
                level.as_str()
            );
        }
    }

    /// The levels are different statements about the host, not one statement at
    /// several volumes.
    #[test]
    fn levels_differ_in_what_they_say_about_the_host() {
        // `none` pins the baseline: every tunable named, all off.
        let baseline = OptLevel::None.isa_settings();
        assert_eq!(baseline.len(), TUNABLE_FEATURES.len());
        assert!(baseline.iter().all(|&(_, value)| value == "false"));

        // `speed` defers to cranelift-native's inference by saying nothing.
        assert!(OptLevel::Speed.isa_settings().is_empty());

        // `all` answers the same set of knobs, from detection.
        let host = OptLevel::All.isa_settings();
        assert_eq!(host.len(), TUNABLE_FEATURES.len());
        for &(name, _) in &host {
            assert!(
                TUNABLE_FEATURES.contains(&name),
                "{name} is tuned but not baselined"
            );
        }
        assert!(
            host.iter()
                .all(|&(_, value)| value == "true" || value == "false")
        );

        // `fast` says what `all` says: the tiers of one run share an ISA.
        assert_eq!(OptLevel::Fast.isa_settings(), host);
    }

    #[test]
    fn fast_trades_the_optimiser_for_the_single_pass_allocator() {
        let flags = OptLevel::Fast.flags();
        assert!(flags.opt_level() == settings::OptLevel::None);
        if regalloc_override().is_none() {
            assert!(flags.regalloc_algorithm() == settings::RegallocAlgorithm::SinglePass);
            assert!(
                OptLevel::All.flags().regalloc_algorithm()
                    == settings::RegallocAlgorithm::Backtracking
            );
        }
    }

    /// The knobs that are ABI or correctness decisions stay out of the tuning,
    /// at every level - a JIT that stopped signing return addresses because the
    /// user asked for `none` would be a different ABI, not a slower one.
    #[test]
    fn abi_settings_are_not_tunable() {
        for level in [OptLevel::None, OptLevel::Speed, OptLevel::All] {
            for &(name, _) in &level.isa_settings() {
                assert!(
                    !matches!(
                        name,
                        "has_cmpxchg16b"
                            | "has_pauth"
                            | "use_bti"
                            | "sign_return_address"
                            | "sign_return_address_all"
                            | "sign_return_address_with_bkey"
                    ),
                    "{} touches {name}",
                    level.as_str()
                );
            }
        }
    }

    /// Detection is per-run state, so it must be the *same* per-run state everywhere.
    #[test]
    fn the_cached_settings_are_the_level_settings() {
        assert_eq!(isa_settings(), opt_level().isa_settings().as_slice());
    }
}
