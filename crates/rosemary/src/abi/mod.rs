use core::fmt;

use machish::memory::AddressSpace;

pub mod table;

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
            AbiError::Nested { symbol, reason } => {
                write!(f, "{symbol}: {reason}")
            }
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
