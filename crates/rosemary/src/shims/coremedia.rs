use std::ffi::c_void;
use std::sync::LazyLock;

use coremedia::CMTime;
use microlift::arch::x86_64::context::RegisterContext;

use crate::abi::aggregate::Shape;
use crate::abi::{ArgType as T, Callbacks, GuestMemory, Result};
use crate::thunk::ThunkSignature;

use super::host::builtin_or_host;
use crate::shims::bind;

/// The function `symbol` forwards to, as `F`.
///
/// # Safety
///
/// `F` must be the `extern "C"` function pointer type `symbol` is declared with.
unsafe fn entry<F: Copy>(symbol: &str) -> Result<F> {
    const { assert!(size_of::<F>() == size_of::<u64>()) };
    let address = builtin_or_host(symbol)?;
    // SAFETY: a function pointer is one address wide (checked above), and the
    // caller vouches for the signature.
    Ok(unsafe { core::mem::transmute_copy::<u64, F>(&address) })
}

/// The `n`th `CMTime` in the guest's stack argument area. The call has not
/// pushed a return address yet, so the area starts at `rsp`.
fn time_argument(
    symbol: &str,
    ctx: &RegisterContext,
    mem: &mut dyn GuestMemory,
    n: u64,
) -> Result<CMTime> {
    let at = ctx.rsp.wrapping_add(n * size_of::<CMTime>() as u64);
    let middle = mem.read_u64(at.wrapping_add(8), symbol)?;
    Ok(CMTime {
        value: mem.read_u64(at, symbol)? as i64,
        timescale: middle as i32,
        flags: (middle >> 32) as u32,
        epoch: mem.read_u64(at.wrapping_add(16), symbol)? as i64,
    })
}

/// `OSStatus VTCompressionSessionCompleteFrames(VTCompressionSessionRef session,
/// CMTime completeUntilPresentationTimeStamp)`
fn complete_frames(
    symbol: &str,
    ctx: &mut RegisterContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    // SAFETY: the declaration from VTCompressionSession.h.
    let f = unsafe { entry::<extern "C" fn(u64, CMTime) -> i32>(symbol)? };
    let until = time_argument(symbol, ctx, mem, 0)?;
    super::set_int_return(ctx, f(ctx.rdi, until));
    Ok(())
}

/// `OSStatus VTCompressionSessionEncodeFrame(VTCompressionSessionRef session,
/// CVImageBufferRef imageBuffer, CMTime presentationTimeStamp, CMTime duration,
/// CFDictionaryRef frameProperties, void *sourceFrameRefcon, VTEncodeInfoFlags
/// *infoFlagsOut)`
///
/// The two times go on the stack and take no registers, so the last three
/// arguments are in `rdx`, `rcx` and `r8`.
fn encode_frame(symbol: &str, ctx: &mut RegisterContext, mem: &mut dyn GuestMemory) -> Result<()> {
    type EncodeFrame = extern "C" fn(u64, u64, CMTime, CMTime, u64, u64, u64) -> i32;
    // SAFETY: the declaration from VTCompressionSession.h. The output callback
    // was substituted when the session was created.
    let f = unsafe { entry::<EncodeFrame>(symbol)? };
    let pts = time_argument(symbol, ctx, mem, 0)?;
    let duration = time_argument(symbol, ctx, mem, 1)?;
    // The encoder is the host's even with the builtin frameworks, and cannot
    // read this runtime's pixel buffers; it is handed a copy the host made.
    let copy = match crate::frameworks::using_builtin() {
        // SAFETY: the guest's buffer argument, null or an object.
        true => unsafe { corevideo::pixel_buffer::host_copy(ctx.rsi as usize as *const c_void) },
        false => None,
    };
    let image = copy.map_or(ctx.rsi, |copy| copy as usize as u64);
    let status = f(ctx.rdi, image, pts, duration, ctx.rdx, ctx.rcx, ctx.r8);
    if let Some(copy) = copy {
        // SAFETY: the reference `host_copy` returned; the encoder took its own.
        unsafe { corefoundation::api::CFRelease(copy) };
    }
    super::set_int_return(ctx, status);
    Ok(())
}

/// The callback's two 24-byte times are passed on the guest SysV stack,
/// but by pointer to a caller-owned copy on AAPCS64 hosts.
pub(crate) fn decompression_output_signature() -> ThunkSignature {
    static SIGNATURE: LazyLock<ThunkSignature> = LazyLock::new(decompression_output_shape);
    SIGNATURE.clone()
}

fn decompression_output_shape() -> ThunkSignature {
    let time = crate::abi::table::cm_time();
    ThunkSignature::new(
        vec![
            Shape::Scalar(T::Pointer),
            Shape::Scalar(T::Pointer),
            Shape::Scalar(T::SignedWord),
            Shape::Scalar(T::UnsignedWord),
            Shape::Scalar(T::Pointer),
            time.clone(),
            time,
        ],
        None,
    )
    .expect("the VideoToolbox output callback uses a supported ABI")
}

/// `VTDecompressionOutputCallbackRecord` - a function pointer and its refcon.
#[repr(C)]
struct OutputCallbackRecord {
    callback: u64,
    refcon: u64,
}

/// `OSStatus VTDecompressionSessionCreate(CFAllocatorRef allocator,
/// CMVideoFormatDescriptionRef videoFormatDescription, CFDictionaryRef
/// videoDecoderSpecification, CFDictionaryRef destinationImageBufferAttributes, const
/// VTDecompressionOutputCallbackRecord *outputCallback, VTDecompressionSessionRef
/// *decompressionSessionOut)`
///
/// The callback is inside a record, which per-argument substitution cannot see
/// into, so the host gets a local copy of the record with its callback thunked.
fn decompression_session_create(
    symbol: &str,
    ctx: &mut RegisterContext,
    mem: &mut dyn GuestMemory,
    callbacks: &dyn Callbacks,
) -> Result<()> {
    type SessionCreate = extern "C" fn(u64, u64, u64, u64, *const OutputCallbackRecord, u64) -> i32;
    // SAFETY: the declaration from VTDecompressionSession.h.
    let f = unsafe { entry::<SessionCreate>(symbol)? };
    let record = match ctx.r8 {
        0 => None,
        va => Some(OutputCallbackRecord {
            callback: callbacks.substitute_typed(
                symbol,
                mem.read_u64(va, symbol)?,
                decompression_output_signature(),
            )?,
            refcon: mem.read_u64(va + 8, symbol)?,
        }),
    };
    // VideoToolbox copies the record during the call, so a local one suffices.
    let record_ptr = record.as_ref().map_or(core::ptr::null(), |r| r as *const _);
    let status = f(ctx.rdi, ctx.rsi, ctx.rdx, ctx.rcx, record_ptr, ctx.r9);
    super::set_int_return(ctx, status);
    Ok(())
}

pub fn shim_for(name: &str) -> Option<super::Shim> {
    Some(match name {
        "VTCompressionSessionCompleteFrames" => {
            bind!("VTCompressionSessionCompleteFrames" => complete_frames)
        }
        "VTCompressionSessionEncodeFrame" => {
            bind!("VTCompressionSessionEncodeFrame" => encode_frame)
        }
        _ => return None,
    })
}

/// Whether `name` is this module's one callback-carrying shim.
pub fn callback_shim_for(name: &str) -> Option<crate::signal::Shim> {
    match name {
        "VTDecompressionSessionCreate" => {
            Some(bind!(callback "VTDecompressionSessionCreate" => decompression_session_create))
        }
        _ => None,
    }
}
