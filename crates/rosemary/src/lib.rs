#![allow(
    clippy::chunks_exact_to_as_chunks,
    clippy::collapsible_if,
    clippy::doc_lazy_continuation,
    clippy::drop_non_drop,
    clippy::if_same_then_else,
    clippy::identity_op,
    clippy::manual_is_multiple_of,
    clippy::missing_safety_doc,
    clippy::needless_borrow,
    clippy::obfuscated_if_else,
    clippy::question_mark,
    clippy::redundant_closure,
    clippy::type_complexity,
    clippy::unnecessary_cast
)]

pub mod abi;
pub mod aot;
pub mod atomic128;
pub mod audit;
pub mod bridge;
/// Resolve guest `.app` bundles and their executables on any host.
pub mod bundle;
pub mod cache;
pub mod codemap;
pub mod cxxlib;
pub mod dispatch;
pub mod dyld;
mod entry;
pub mod exec;
pub mod fault;
pub mod fork;
pub mod fxsave;
pub mod guest;
pub mod heapcheck;
pub mod host;
pub mod interp;
pub mod interpose;
pub mod iret;
pub mod jit;
pub mod jmpbuf;
mod landing;
pub mod lldb;
mod mcontext;
pub mod prelift;
pub mod program;
mod recover;
pub mod region;
pub mod retstub;
pub mod shims;
mod siginfo;
pub mod signal;
pub mod smc;
pub mod stack;
pub mod startup;
pub mod stats;
/// The Steam bridge, which puts a guest's Steamworks calls on the host's own
/// Steam client instead of a macOS one that does not exist here.
pub mod steam;
pub mod thread;
pub mod thunk;
pub mod thunk_stub;
pub mod tls;
pub mod trace;
pub mod trampoline;
pub mod unwind;
pub mod userland;
pub mod vm;

pub fn darwin_name(symbol: &str) -> &str {
    symbol.strip_prefix('_').unwrap_or(symbol)
}

/// The frameworks this tree implements, and whether they are the ones in use.
pub mod frameworks;

/// Realizing the guest's Objective-C classes, and servicing the messages it sends.
///
/// Not gated, because the runtime it talks to need not be the host's: everything
/// here goes through libobjc's public C API, and [`objc::host`] chooses between
/// the host's implementation of that API and this tree's own.
pub mod objc;
pub mod objcexc;

/// `OpenGL.framework` in the link chains; the framework is the `opengl` crate.
pub mod gl;
pub mod openal;

/// Subsystems that exist because macOS does.
///
/// [`gui`] is the debug overlay drawn through Metal and AppKit, [`profile`] a
/// sampler built on Mach thread suspension, and [`compat`] a `NSUserDefaults`
/// registration.
/// None of them has a meaning on a host with none of those, and none is stubbed:
/// a guest that imports into one is refused by name at the import. See
/// [`darwin::divergent`].
#[cfg(target_os = "macos")]
pub mod compat;
#[cfg(target_os = "macos")]
pub mod gui;
#[cfg(target_os = "macos")]
pub mod profile;

pub use abi::{AbiError, Classification, call_import};
pub use audit::{CallTargetAudit, UnresolvedCall, audit_call_targets};
pub use exec::{Engine, Execution, Native};
pub use program::{ImportPolicy, Program, ProgramError};
pub use vm::{Vm, VmError};
