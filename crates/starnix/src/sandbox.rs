//! The host kernel's own confinement of a process by a sandbox profile.
//!
//! macOS has it as Seatbelt. A host without it compiles no profile, and answers
//! for every process that it is not confined.

use std::ffi::{CStr, CString};
use std::io;
use std::path::PathBuf;

use crate::sys;

/// A compiled profile, which any process of this host can apply to itself.
#[derive(Clone, Debug, Default)]
pub struct Profile {
    /// The name of a profile the kernel has built in, which this one extends.
    pub builtin: Option<CString>,
    pub bytecode: Vec<u8>,
}

/// What a question about an operation names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Subject {
    Path = 1,
    GlobalName = 2,
    LocalName = 3,
}

/// Compile a profile in the host's own profile language. The error is the
/// compiler's message.
pub fn compile(source: &CStr, parameters: &[(CString, CString)]) -> Result<Profile, Vec<u8>> {
    sys::sandbox::compile(source, parameters)
}

/// Confine this process for the rest of its life, and every one it makes.
pub fn apply(profile: &Profile) -> io::Result<()> {
    sys::sandbox::apply(profile)
}

/// Whether the process is in a sandbox.
pub fn confined(pid: i32) -> bool {
    sys::sandbox::denies(pid, None, None)
}

/// Whether the process's sandbox, if it is in one, lets it do `operation`, to
/// `subject` or to anything at all. Asking leaves no trace in the host's log.
pub fn allows(pid: i32, operation: &CStr, subject: Option<(Subject, &CStr)>) -> bool {
    !sys::sandbox::denies(pid, Some(operation), subject)
}

/// A token that lets the process that consumes it reach `path`, if this one can.
pub fn issue_file(class: &CStr, path: &CStr, flags: u32) -> io::Result<CString> {
    sys::sandbox::issue_file(class, path, flags)
}

/// Widen this process's sandbox by what `token` was issued for.
pub fn consume(token: &CStr) -> io::Result<i64> {
    sys::sandbox::consume(token)
}

/// Give up what [`consume`] added.
pub fn release(handle: i64) -> io::Result<()> {
    sys::sandbox::release(handle)
}

/// The libraries this process has loaded besides the system's own, which a
/// program started inside a sandbox has to be let load again.
pub fn libraries() -> Vec<PathBuf> {
    sys::sandbox::libraries()
}

/// The answers of a host with no such confinement.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) mod none {
    use super::{Profile, Subject};
    use std::ffi::{CStr, CString};
    use std::io;
    use std::path::PathBuf;

    pub fn compile(_: &CStr, _: &[(CString, CString)]) -> Result<Profile, Vec<u8>> {
        Err(b"this host has no sandbox profiles".to_vec())
    }

    pub fn apply(_: &Profile) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn denies(_: i32, _: Option<&CStr>, _: Option<(Subject, &CStr)>) -> bool {
        false
    }

    pub fn issue_file(_: &CStr, _: &CStr, _: u32) -> io::Result<CString> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn consume(_: &CStr) -> io::Result<i64> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn release(_: i64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn libraries() -> Vec<PathBuf> {
        Vec::new()
    }
}
