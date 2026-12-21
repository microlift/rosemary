//! Failures native execution can report.

use core::fmt;

use crate::abi::AbiError;

/// Anything that stops a natively executed guest.
#[derive(Debug)]
pub enum VmError {
    /// The program could not be loaded or linked.
    Load { path: String, reason: String },
    /// Nothing at this address is guest code.
    NoCode { pc: u64 },
    /// An intercepted import could not be called. See [`AbiError`]: every
    /// variant names the symbol.
    Abi(AbiError),
    /// The guest stack could not be reserved or written.
    Stack { source: machish::Error },
}

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VmError::Load { path, reason } => write!(f, "{path}: {reason}"),
            VmError::NoCode { pc } => write!(f, "no guest code at {pc:#x}"),
            VmError::Abi(e) => write!(f, "{e}"),
            VmError::Stack { source } => write!(f, "guest stack: {source}"),
        }
    }
}

impl std::error::Error for VmError {}
