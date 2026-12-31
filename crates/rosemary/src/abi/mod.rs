use crate::guest::{Arch, GuestContext};
use core::fmt;

use machish::memory::AddressSpace;

use microlift::core::abi::CallAbi;
pub use microlift::function_traits::{DynamicSymbol, FunctionArgumentType as ArgType};

pub mod aggregate;
pub mod marshal;
pub mod table;

use static_init::dynamic;
pub use table::{FunctionAbi, Lookup};

/// The convention the guest passes arguments in.
///
/// A property of the binary being translated - an Intel macOS executable is SysV AMD64
/// - and not of the machine this runs on.
pub fn guest_call_abi() -> CallAbi {
    guest_call_abi_ref().clone()
}

/// [`guest_call_abi`] without building one.
///
/// A [`CallAbi`] owns two `Vec`s - six integer argument registers and eight vector ones
/// - so constructing it is two heap allocations, and [`marshal::call_types`] did it
/// *per intercepted call* purely to ask where the arguments are.
pub fn guest_call_abi_ref() -> &'static CallAbi {
    #[dynamic]
    static X86_64: CallAbi = CallAbi::sysv_amd64();
    #[dynamic]
    static ARM64: CallAbi = CallAbi::apple_aapcs64();
    match crate::guest::arch() {
        Arch::X86_64 => &X86_64,
        Arch::Arm64 => &ARM64,
    }
}

/// Anything that stops an intercepted call from being made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AbiError {
    /// Nothing in [`table`] describes this symbol.
    NoSignature { symbol: String },
    /// Known, and deliberately not callable - see the reason.
    Refused {
        symbol: String,
        reason: &'static str,
    },
    /// Variadic, and no shim implements it. Variadics cannot be forwarded generically.
    NoShim { symbol: String },
    /// The signature is known but this marshaller cannot express the call:
    /// more than eight integer or eight floating-point arguments.
    Unmarshallable {
        symbol: String,
        reason: &'static str,
    },
    /// The import resolved to nothing - an unsatisfied weak import, whose slot
    /// holds zero. Calling it would jump to null.
    Unsatisfied { symbol: String },
    /// A guest memory access failed: a stack argument or a string argument
    /// pointing outside anything mapped.
    Memory { symbol: String, addr: u64 },
    /// A shim called *into the guest* and that call failed. The payload is the inner
    /// failure, rendered.
    Nested { symbol: String, reason: String },
}

impl AbiError {
    /// The same failure, said about `symbol` instead.
    pub fn renaming(self, symbol: String) -> Self {
        match self {
            AbiError::NoSignature { .. } => AbiError::NoSignature { symbol },
            AbiError::Refused { reason, .. } => AbiError::Refused { symbol, reason },
            AbiError::NoShim { .. } => AbiError::NoShim { symbol },
            AbiError::Unmarshallable { reason, .. } => AbiError::Unmarshallable { symbol, reason },
            AbiError::Unsatisfied { .. } => AbiError::Unsatisfied { symbol },
            AbiError::Memory { addr, .. } => AbiError::Memory { symbol, addr },
            AbiError::Nested { reason, .. } => AbiError::Nested { symbol, reason },
        }
    }

    /// The symbol the failure is about. Always present, by construction.
    pub fn symbol(&self) -> &str {
        match self {
            AbiError::NoSignature { symbol }
            | AbiError::Refused { symbol, .. }
            | AbiError::NoShim { symbol }
            | AbiError::Unmarshallable { symbol, .. }
            | AbiError::Unsatisfied { symbol }
            | AbiError::Memory { symbol, .. }
            | AbiError::Nested { symbol, .. } => symbol,
        }
    }
}

impl fmt::Display for AbiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AbiError::NoSignature { symbol } => {
                write!(f, "{symbol}: no signature; add one to rosemary::abi::table")
            }
            AbiError::Refused { symbol, reason } => write!(f, "{symbol}: not callable: {reason}"),
            AbiError::NoShim { symbol } => {
                write!(f, "{symbol}: variadic, and no shim implements it")
            }
            AbiError::Unmarshallable { symbol, reason } => {
                write!(f, "{symbol}: cannot be marshalled: {reason}")
            }
            AbiError::Unsatisfied { symbol } => {
                write!(f, "{symbol}: unsatisfied import, resolved to null")
            }
            AbiError::Memory { symbol, addr } => {
                write!(f, "{symbol}: guest memory at {addr:#x} is not readable")
            }
            AbiError::Nested { symbol, reason } => write!(f, "{symbol}: {reason}"),
        }
    }
}

impl std::error::Error for AbiError {}

/// Result of an intercepted call.
pub type Result<T> = core::result::Result<T, AbiError>;

/// The guest's memory, as the marshaller and the shims need it.
pub trait GuestMemory {
    fn read(&self, va: u64, out: &mut [u8]) -> core::result::Result<(), machish::Error>;
    fn write(&mut self, va: u64, data: &[u8]) -> core::result::Result<(), machish::Error>;
}

impl<S: AddressSpace> GuestMemory for S {
    fn read(&self, va: u64, out: &mut [u8]) -> core::result::Result<(), machish::Error> {
        AddressSpace::read(self, va, out)
    }

    fn write(&mut self, va: u64, data: &[u8]) -> core::result::Result<(), machish::Error> {
        AddressSpace::write(self, va, data)
    }
}

/// Longest C string a shim will follow before giving up.
///
/// Totality, not policy.
pub const MAX_CSTR: usize = 64 * 1024;

impl dyn GuestMemory + '_ {
    /// Read one 64-bit little-endian word.
    pub fn read_u64(&self, va: u64, symbol: &str) -> Result<u64> {
        let mut buf = [0u8; 8];
        self.read(va, &mut buf).map_err(|_| AbiError::Memory {
            symbol: symbol.to_string(),
            addr: va,
        })?;
        Ok(u64::from_le_bytes(buf))
    }

    /// Read one 32-bit little-endian word - a `wchar_t`, on both sides.
    pub fn read_u32(&self, va: u64, symbol: &str) -> Result<u32> {
        let mut buf = [0u8; 4];
        self.read(va, &mut buf).map_err(|_| AbiError::Memory {
            symbol: symbol.to_string(),
            addr: va,
        })?;
        Ok(u32::from_le_bytes(buf))
    }

    /// Write one 64-bit little-endian word.
    pub fn write_u64(&mut self, va: u64, value: u64, symbol: &str) -> Result<()> {
        self.write(va, &value.to_le_bytes())
            .map_err(|_| AbiError::Memory {
                symbol: symbol.to_string(),
                addr: va,
            })
    }

    /// Read `len` bytes, or report which address could not be followed.
    pub fn read_bytes(&self, va: u64, len: usize, symbol: &str) -> Result<Vec<u8>> {
        let mut out = vec![0u8; len];
        self.read(va, &mut out).map_err(|_| AbiError::Memory {
            symbol: symbol.to_string(),
            addr: va,
        })?;
        Ok(out)
    }

    /// Write `data`, or report which address could not be followed.
    pub fn write_bytes(&mut self, va: u64, data: &[u8], symbol: &str) -> Result<()> {
        self.write(va, data).map_err(|_| AbiError::Memory {
            symbol: symbol.to_string(),
            addr: va,
        })
    }

    /// Read a NUL-terminated string, capped at [`MAX_CSTR`] bytes.
    ///
    /// Reads a byte at a time rather than a block, because the string may end
    /// one byte before the end of a mapped region and a block read would fail
    /// on bytes the guest never asked about.
    pub fn read_cstr(&self, va: u64, symbol: &str) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for i in 0..MAX_CSTR as u64 {
            let mut b = [0u8; 1];
            self.read(va.wrapping_add(i), &mut b)
                .map_err(|_| AbiError::Memory {
                    symbol: symbol.to_string(),
                    addr: va,
                })?;
            if b[0] == 0 {
                return Ok(out);
            }
            out.push(b[0]);
        }
        Ok(out)
    }
}

/// Service one intercepted call.
pub fn call_import(
    symbol: &str,
    tag: u64,
    host: u64,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    call_import_with(symbol, tag, host, ctx, mem, &NoCallbacks)
}

/// [`call_import`], with somewhere for a guest function pointer to go.
pub fn call_import_with(
    symbol: &str,
    tag: u64,
    host: u64,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    callbacks: &dyn Callbacks,
) -> Result<()> {
    call_planned(plan(symbol, tag, host), symbol, host, ctx, mem, callbacks)
}

/// What a call to one import comes to.
///
/// Every question in it is asked of the symbol's *name* - a shim match, a table
/// hash, the trace list - and none of the answers change once start-up is over,
/// so a caller that services the same site repeatedly asks once and keeps this.
/// See `ImportSite::plan`.
#[derive(Clone, Copy)]
pub struct Plan {
    route: Route,
    /// `ROSEMARY_TRACE_CALL` names this symbol.
    traced: bool,
}

#[derive(Clone, Copy)]
enum Route {
    Unsatisfied,
    Shim(crate::shims::Resolved),
    Call(&'static FunctionAbi),
    Aggregate(&'static table::AggregateAbi),
    /// Described, but variadic and with no shim to read its arguments.
    Variadic,
    Refused(&'static str),
    Unknown,
}

/// Work out how a call to `symbol`, resolved to `host`, is serviced.
pub fn plan(symbol: &str, tag: u64, host: u64) -> Plan {
    let route = if host == 0 {
        Route::Unsatisfied
    } else if let Some(shim) = crate::shims::resolve(symbol) {
        // Shims first, unconditionally: a shim exists precisely because passing the
        // call through would be wrong, so it must win over any table entry.
        Route::Shim(shim)
    } else {
        match table::lookup(tag, symbol) {
            Lookup::Known(abi) if abi.variadic => Route::Variadic,
            Lookup::Known(abi) => Route::Call(abi),
            Lookup::Aggregate(abi) => Route::Aggregate(abi),
            Lookup::Refused(reason) => Route::Refused(reason),
            Lookup::Unknown => Route::Unknown,
        }
    };
    Plan {
        route,
        traced: crate::trace::watching(symbol),
    }
}

/// Service one call to `symbol` as `plan`, which [`plan`] made for the same
/// `symbol` and `host`.
#[inline]
pub fn call_planned(
    plan: Plan,
    symbol: &str,
    host: u64,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    callbacks: &dyn Callbacks,
) -> Result<()> {
    if !plan.traced {
        return call_route(plan.route, symbol, host, ctx, mem, callbacks);
    }
    crate::trace::entering(symbol, ctx);
    let result = call_route(plan.route, symbol, host, ctx, mem, callbacks);
    crate::trace::leaving(symbol, ctx, &result);
    result
}

/// [`call_planned`], without the trace around it.
#[inline]
fn call_route(
    route: Route,
    symbol: &str,
    host: u64,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    callbacks: &dyn Callbacks,
) -> Result<()> {
    match route {
        Route::Shim(shim) => shim.call(ctx, mem, callbacks),
        Route::Aggregate(abi) => {
            marshal::call_shapes(symbol, &abi.shapes, host, ctx, mem, &marshal::Verbatim)
        }
        Route::Call(abi) => marshal::call_with(symbol, abi, host, ctx, mem, callbacks),
        Route::Unsatisfied => Err(AbiError::Unsatisfied {
            symbol: symbol.to_string(),
        }),
        Route::Variadic => Err(AbiError::NoShim {
            symbol: symbol.to_string(),
        }),
        Route::Refused(reason) => Err(AbiError::Refused {
            symbol: symbol.to_string(),
            reason,
        }),
        Route::Unknown => Err(AbiError::NoSignature {
            symbol: symbol.to_string(),
        }),
    }
}

/// How a guest function pointer becomes something the host can call.
pub trait Callbacks {
    /// The guest entry to call directly when no host thunk is needed.
    fn guest_target(&self, _va: u64) -> Option<u64> {
        None
    }

    /// What to pass the host in place of the guest's function-pointer argument `va`,
    /// while servicing `symbol`.
    fn substitute(&self, symbol: &str, va: u64) -> Result<u64>;

    /// Substitute a callback with an exact host/guest ABI signature.
    ///
    /// A generic thunk cannot carry by-value aggregates that live on the
    /// guest stack. Implementations without a typed trampoline must refuse
    /// this operation instead of losing callback arguments.
    fn substitute_typed(
        &self,
        symbol: &str,
        va: u64,
        _signature: crate::thunk::ThunkSignature,
    ) -> Result<u64> {
        if va == 0 {
            return Ok(0);
        }
        Err(AbiError::Refused {
            symbol: symbol.to_string(),
            reason: "takes a typed guest callback, and this caller has no typed thunk",
        })
    }

    /// The guest address behind `va`, if `va` is a thunk this runtime handed out; `va`
    /// otherwise.
    ///
    /// The direction [`Callbacks::substitute`] alone cannot express, and it is not
    /// symmetry for its own sake.
    fn unsubstitute(&self, va: u64) -> u64 {
        va
    }
}

/// The bridge for a caller that has no JIT to re-enter - the marshaller's own tests,
/// and [`call_import`] itself.
pub struct NoCallbacks;

impl Callbacks for NoCallbacks {
    fn substitute(&self, symbol: &str, va: u64) -> Result<u64> {
        if va == 0 {
            return Ok(0);
        }
        Err(AbiError::Refused {
            symbol: symbol.to_string(),
            reason: "takes a guest function pointer, and this caller has no JIT to re-enter",
        })
    }
}

#[cfg(test)]
mod callback_tests {
    use super::{AbiError, Callbacks, NoCallbacks};
    use crate::thunk::ThunkSignature;

    #[test]
    fn sample_readiness_callback_reenters_guest_only_on_slow_path() {
        use super::{Classification, classify};
        assert_eq!(
            classify(0, "CMSampleBufferMakeDataReady"),
            Classification::Slow
        );
        assert_eq!(
            classify(0, "_CMSampleBufferMakeDataReady"),
            Classification::Slow
        );
        let super::table::Lookup::Known(abi) =
            super::table::lookup(0, "CMSampleBufferMakeDataReady")
        else {
            panic!("sample readiness import ABI is missing");
        };
        assert!(abi.reenters_guest);
    }

    #[test]
    fn a_null_typed_callback_needs_no_jit() {
        let signature = ThunkSignature::new(vec![], None).unwrap();
        assert_eq!(
            NoCallbacks
                .substitute_typed("test", 0, signature.clone())
                .unwrap(),
            0
        );
        assert_eq!(NoCallbacks.substitute("test", 0).unwrap(), 0);
        assert!(matches!(
            NoCallbacks.substitute_typed("test", 0x1234, signature),
            Err(AbiError::Refused { .. })
        ));
    }
}

/// How an import will be reached, once classified.
///
/// The summary the driver prints, and the shape of the acceptance question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Classification {
    /// Signature known and marshallable: inlined by the lifter, no VM exit.
    Fast,
    /// Serviced at an `ImportedFunctionCall` exit - a variadic with a shim, or
    /// a signature this marshaller cannot inline.
    Slow,
    /// Known and deliberately not callable: data read through its slot, or a
    /// callback whose shape the host->guest thunk cannot carry.
    Refused(&'static str),
    /// Nothing describes it. The one outcome the acceptance test forbids.
    Unknown,
}

/// These host calls can run a guest handler while waiting or raising a signal, as host
/// Objective-C methods can. They hold no runtime locks and require a published register
/// context.
const INTERRUPTIBLE: &[&str] = &[
    "CFRunLoopRun",
    "CFRunLoopRunInMode",
    "NSApplicationMain",
    "ReceiveNextEvent",
    "accept",
    "connect",
    "dispatch_group_wait",
    "dispatch_semaphore_wait",
    "dispatch_sync_f",
    "flock",
    "kevent",
    "kevent64",
    "kill",
    "mach_msg",
    "mach_msg_overwrite",
    "mach_msg_receive",
    "mach_wait_until",
    "nanosleep",
    "os_sync_wait_on_address",
    "os_sync_wait_on_address_with_timeout",
    "pause",
    "poll",
    "pselect",
    "pthread_cond_timedwait",
    "pthread_cond_timedwait_relative_np",
    "pthread_cond_wait",
    "pthread_join",
    "pthread_kill",
    "pwrite",
    "raise",
    "select",
    "sem_wait",
    "semaphore_timedwait",
    "semaphore_timedwait_signal",
    "semaphore_wait",
    "semaphore_wait_signal",
    "semop",
    "send",
    "sendmsg",
    "sendto",
    "sigsuspend",
    "sigwait",
    "sleep",
    "tcdrain",
    "ulock_wait",
    "ulock_wait2",
    "usleep",
    "wait",
    "wait4",
    "waitid",
    "waitpid",
    "write",
    "writev",
];

/// Keep registers visible across other calls. Wrappers such as `shims::fill`
/// choose the point at which a handler can safely run.
const NEEDS_CONTEXT: &[&str] = &[
    "fsync",
    "open",
    "openat",
    "pread",
    "pthread_sigmask",
    "pthread_yield_np",
    "read",
    "readv",
    "recv",
    "recvfrom",
    "recvmsg",
    "sched_yield",
    "sigprocmask",
];

/// Decide how `symbol` will be reached, without calling anything.
pub fn classify(tag: u64, symbol: &str) -> Classification {
    let lookup = table::lookup(tag, symbol);
    let name = symbol.trim_start_matches('_');
    match lookup {
        _ if crate::shims::is_shimmed(symbol) => {
            if promotable_abi(symbol).is_some_and(can_inline) {
                Classification::Fast
            } else {
                Classification::Slow
            }
        }
        Lookup::Aggregate(abi) if abi.fast.is_some() => Classification::Fast,
        Lookup::Aggregate(_) => Classification::Slow,
        Lookup::Known(abi) if abi.variadic => Classification::Slow,
        // A fast import is inlined by the lifter, which passes the guest's
        // registers straight through - including the function pointer that has
        // to become a thunk first.
        Lookup::Known(abi) if !abi.callbacks.is_empty() => Classification::Slow,
        Lookup::Known(abi) if abi.reenters_guest || abi.reads_caller => Classification::Slow,
        Lookup::Known(_) if INTERRUPTIBLE.contains(&name) || NEEDS_CONTEXT.contains(&name) => {
            Classification::Slow
        }
        Lookup::Known(abi) if can_inline(abi) => Classification::Fast,
        Lookup::Known(_) => Classification::Slow,
        Lookup::Refused(reason) => Classification::Refused(reason),
        Lookup::Unknown => Classification::Unknown,
    }
}

fn can_inline(abi: &FunctionAbi) -> bool {
    !marshal::has_anonymous_arguments(abi)
        && guest_call_abi_ref().can_fast_call(abi.types)
        && marshal::is_marshallable(abi)
}

#[derive(Clone, Copy, Debug)]
pub enum PromotedAbi {
    Scalar(&'static FunctionAbi),
    Aggregate(
        &'static str,
        &'static std::sync::Arc<microlift::core::aggregate::AggregateSignature>,
    ),
}

/// An import as an inlined native call
#[derive(Clone, Copy, Debug)]
pub struct Promotion {
    /// The signature microlift reproduces, built from the entry's own row.
    pub abi: PromotedAbi,
    /// The address to call: the host's own, or a substituting function of this
    /// runtime's.
    pub address: u64,
}

/// A shim that can be called directly at this resolution.
pub fn promotion(name: &str, resolved: u64) -> Option<Promotion> {
    crate::objc::fast::promotion(name, resolved)
        .or_else(|| crate::shims::function(name)?.promotion(resolved))
}

/// `site` as an inlined native call, if it may be one: a shimmed symbol only
/// through its shim's [`promotion`], anything else at the address it resolved to.
pub fn site_promotion(site: &crate::program::ImportSite) -> Option<Promotion> {
    if classify(site.tag, &site.symbol) != Classification::Fast {
        return None;
    }
    if crate::shims::is_shimmed(&site.symbol) {
        return promotion(&site.symbol, site.resolved);
    }
    match table::lookup(site.tag, &site.symbol) {
        Lookup::Aggregate(abi) => Some(Promotion {
            abi: PromotedAbi::Aggregate(abi.name, abi.fast.as_ref()?),
            address: site.resolved,
        }),
        Lookup::Known(abi) => Some(Promotion {
            abi: PromotedAbi::Scalar(abi),
            address: site.resolved,
        }),
        _ => None,
    }
}

/// The signature of a promotable entry, for a caller that only wants to classify it.
///
/// [`classify`] asks this so the audit reports how an import will really be reached;
/// [`promotion`] is what actually decides, because only it knows the resolved address.
pub fn promotable_abi(name: &str) -> Option<&'static FunctionAbi> {
    crate::objc::fast::abi_of(name).or_else(|| Some(crate::shims::function(name)?.abi))
}

/// The library a promoted import's callee comes from: the one that bound the site,
/// or this runtime when the promotion substitutes a function of its own.
pub fn provider<'a>(site: &'a crate::program::ImportSite, promotion: &Promotion) -> &'a str {
    if promotion.address != site.resolved {
        return microlift::core::symbol::RUNTIME_PROVIDER;
    }
    site.library
        .as_deref()
        .unwrap_or(microlift::core::symbol::RUNTIME_PROVIDER)
}

/// `site`, promoted, as the inline call microlift emits: keyed by provider, name and
/// ABI, so a cached translation names the callee rather than its address.
pub fn fast_import(
    site: &crate::program::ImportSite,
    promotion: &Promotion,
) -> microlift::core::FastImport {
    use microlift::core::FastImport;
    let provider = provider(site, promotion);
    match promotion.abi {
        PromotedAbi::Scalar(abi) => match extending_signature(abi) {
            Some(signature) => FastImport::aggregate_with_abi(
                provider,
                abi.name,
                promotion.address as usize,
                signature,
                guest_call_abi(),
            ),
            None => FastImport::new(
                provider,
                dynamic_symbol(abi, promotion.address),
                guest_call_abi(),
            ),
        },
        PromotedAbi::Aggregate(name, signature) => FastImport::aggregate_with_abi(
            provider,
            name,
            promotion.address as usize,
            signature.clone(),
            guest_call_abi(),
        ),
    }
}

/// The signature to call `abi` with when it takes an argument narrower than 32 bits.
///
/// The host's callee expects the caller to have extended those, and of Microlift's two
/// lowerings only the one for struct signatures does.
fn extending_signature(
    abi: &FunctionAbi,
) -> Option<std::sync::Arc<microlift::core::aggregate::AggregateSignature>> {
    use microlift::core::aggregate::{AggregateSignature, Shape};
    let narrow = |ty: &ArgType| {
        matches!(
            ty,
            ArgType::SignedByte
                | ArgType::UnsignedByte
                | ArgType::SignedHalfword
                | ArgType::UnsignedHalfword
        )
    };
    if !abi.types.iter().skip(1).any(narrow) {
        return None;
    }
    let shapes: Vec<Shape> = abi.types.iter().copied().map(Shape::Scalar).collect();
    AggregateSignature::new(&shapes).map(std::sync::Arc::new)
}

/// The `DynamicSymbol` microlift wants for a fast import.
pub fn dynamic_symbol(abi: &FunctionAbi, host: u64) -> DynamicSymbol {
    DynamicSymbol {
        name: abi.name,
        value: host as usize as *mut core::ffi::c_void,
        arg_types: abi.types.to_vec(),
        is_ellipsis_function: abi.variadic,
        has_execution_side_effects: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use microlift::core::FastImport;
    use microlift::cranelift_codegen::ir::ArgumentExtension;

    fn known(symbol: &str) -> &'static FunctionAbi {
        match table::lookup(0, symbol) {
            Lookup::Known(abi) => abi,
            _ => panic!("{symbol} has no signature"),
        }
    }

    #[test]
    fn a_direct_call_extends_its_narrow_arguments() {
        let signature = extending_signature(known("_FSFindFolder")).expect("a narrow argument");
        let host = FastImport::aggregate("", "FSFindFolder", 0, signature).host_signature();
        let extensions: Vec<_> = host.params.iter().map(|param| param.extension).collect();
        use ArgumentExtension::{None, Sext, Uext};
        assert_eq!(extensions, [Sext, None, Uext, None]);
        assert!(extending_signature(known("_strlen")).is_none());
    }
}
