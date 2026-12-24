//! Calls in Windows' convention, which gives every argument a slot by its position.

use darwin::rosemary::call::win64;
use microlift::arch::x86_64::context::RegisterContext;
use microlift::core::aggregate::{HostClass, Place};

use super::super::aggregate::Shape;
use super::super::{AbiError, ArgType, GuestMemory, Result};
use super::{Convert, MAX_INDIRECT, fp_arg, int_arg, is_fp, leaf_bits, read_aggregate, read_where};

/// Any number of scalars has slots.
pub(super) fn places(_arguments: impl Iterator<Item = ArgType>, _ret: ArgType) -> bool {
    true
}

/// The arguments so far, a slot each.
pub(super) struct Arguments {
    slots: Vec<u64>,
    /// Copies of aggregates whose addresses are in `slots`.
    copies: Vec<Vec<u128>>,
}

impl Arguments {
    pub(super) fn new() -> Self {
        Arguments {
            slots: Vec::new(),
            copies: Vec::new(),
        }
    }

    /// Adds the next argument.
    pub(super) fn push(&mut self, _symbol: &str, ty: ArgType, raw: u64) -> Result<()> {
        self.slots.push(if is_fp(ty) {
            fp_arg(ty, raw).to_bits()
        } else {
            int_arg(ty, raw)
        });
        Ok(())
    }

    pub(super) fn ready(self, _symbol: &str, _integer_return: bool) -> Result<Call> {
        Ok(Call { arguments: self })
    }
}

/// Read each argument out of the guest and give it its slot.
pub(super) fn gather_args(
    symbol: &str,
    shapes: &[Shape],
    places: &[Place],
    _sret: bool,
    ctx: &RegisterContext,
    mem: &dyn GuestMemory,
    convert: &dyn Convert,
) -> Result<Arguments> {
    let unmarshallable = |reason: &'static str| AbiError::Unmarshallable {
        symbol: symbol.to_string(),
        reason,
    };
    let mut arguments = Arguments::new();
    for (index, (shape, place)) in shapes.iter().skip(1).zip(places).enumerate() {
        match shape {
            Shape::Scalar(ty) => {
                let Place::Scalar(at) = place else {
                    return Err(unmarshallable("a scalar placed as an aggregate"));
                };
                let raw = convert.argument(symbol, index, read_where(symbol, ctx, mem, *at)?)?;
                arguments.push(symbol, *ty, raw)?;
            }
            Shape::Struct(agg) => {
                let bytes = read_aggregate(symbol, ctx, mem, place, agg.size)?;
                match agg.host_class().map_err(unmarshallable)? {
                    HostClass::Integer { .. } => arguments.slots.push(leaf_bits(&bytes, 0, 8)),
                    HostClass::Indirect => {
                        // The convention aligns the caller's copy to sixteen bytes.
                        let copy: Vec<u128> = bytes
                            .chunks(size_of::<u128>())
                            .map(|chunk| {
                                let mut word = [0; size_of::<u128>()];
                                word[..chunk.len()].copy_from_slice(chunk);
                                u128::from_le_bytes(word)
                            })
                            .collect();
                        arguments.slots.push(copy.as_ptr() as u64);
                        arguments.copies.push(copy);
                    }
                    HostClass::Hfa { .. } | HostClass::Eightbytes { .. } => {
                        return Err(unmarshallable("an aggregate classified for the wrong host"));
                    }
                }
            }
        }
    }
    Ok(arguments)
}

/// A call that can be made.
pub(super) struct Call {
    arguments: Arguments,
}

impl Call {
    /// Make the call for a scalar result, and answer the bits of it.
    ///
    /// # Safety
    ///
    /// `host` is a native C function of the arguments pushed that returns `ret`.
    pub(super) unsafe fn scalar(&self, host: u64, ret: ArgType) -> u64 {
        // SAFETY: the caller's obligation.
        let returned = unsafe { win64::call(host, &self.arguments.slots) };
        match ret {
            ArgType::SinglePrecisionFp => returned.vector[0] & u64::from(u32::MAX),
            ArgType::DoublePrecisionFp => returned.vector[0],
            _ => returned.integer,
        }
    }

    /// Make the call for an aggregate, and answer its bytes.
    ///
    /// # Safety
    ///
    /// As [`Self::scalar`], for a function that returns an aggregate of `class`.
    pub(super) unsafe fn aggregate(&self, host: u64, class: HostClass) -> Vec<u8> {
        let slots = &self.arguments.slots;
        if class != HostClass::Indirect {
            // SAFETY: the caller's obligation.
            let returned = unsafe { win64::call(host, slots) };
            return returned.integer.to_le_bytes().to_vec();
        }
        let mut buffer = [0u128; MAX_INDIRECT / size_of::<u128>()];
        let mut with_buffer = Vec::with_capacity(slots.len() + 1);
        with_buffer.push(buffer.as_mut_ptr() as u64);
        with_buffer.extend_from_slice(slots);
        // SAFETY: as above, the buffer for the result ahead of the arguments.
        unsafe { win64::call(host, &with_buffer) };
        buffer.iter().flat_map(|word| word.to_le_bytes()).collect()
    }
}
