use std::ffi::c_void;
use std::sync::LazyLock;

use coremedia::CMTime;

use crate::abi::aggregate::Shape;
use crate::abi::marshal::Arguments;
use crate::abi::{ArgType as T, Callbacks, GuestMemory, Result};
use crate::guest::GuestContext;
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

/// The `n`th argument of a call, a `CMTime` passed by value.
fn time_argument(arguments: &Arguments, n: usize) -> Result<CMTime> {
    let bytes = arguments.bytes(n)?;
    let (words, _) = bytes.as_chunks::<8>();
    let [value, middle, epoch] = [0, 1, 2].map(|n| u64::from_le_bytes(words[n]));
    Ok(CMTime {
        value: value as i64,
        timescale: middle as i32,
        flags: (middle >> 32) as u32,
        epoch: epoch as i64,
    })
}

const POINTER: Shape = Shape::Scalar(T::Pointer);

fn time() -> Shape {
    crate::abi::table::cm_time()
}

/// `OSStatus VTCompressionSessionCompleteFrames(VTCompressionSessionRef session,
/// CMTime completeUntilPresentationTimeStamp)`
fn complete_frames(
    symbol: &str,
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
) -> Result<()> {
    // SAFETY: the declaration from VTCompressionSession.h.
    let f = unsafe { entry::<extern "C" fn(u64, CMTime) -> i32>(symbol)? };
    let arguments = Arguments::of(symbol, vec![POINTER, time()], ctx, mem)?;
    let status = f(arguments.word(0)?, time_argument(&arguments, 1)?);
    ctx.set_int_ret(status);
    Ok(())
}

/// `OSStatus VTCompressionSessionEncodeFrame(VTCompressionSessionRef session,
/// CVImageBufferRef imageBuffer, CMTime presentationTimeStamp, CMTime duration,
/// CFDictionaryRef frameProperties, void *sourceFrameRefcon, VTEncodeInfoFlags
/// *infoFlagsOut)`
fn encode_frame(symbol: &str, ctx: &mut dyn GuestContext, mem: &mut dyn GuestMemory) -> Result<()> {
    type EncodeFrame = extern "C" fn(u64, u64, CMTime, CMTime, u64, u64, u64) -> i32;
    // SAFETY: the declaration from VTCompressionSession.h. The output callback
    // was substituted when the session was created.
    let f = unsafe { entry::<EncodeFrame>(symbol)? };
    let shapes = vec![POINTER, POINTER, time(), time(), POINTER, POINTER, POINTER];
    let arguments = Arguments::of(symbol, shapes, ctx, mem)?;
    let buffer = arguments.word(1)?;
    // The encoder is the host's even with the builtin frameworks, and cannot
    // read this runtime's pixel buffers; it is handed a copy the host made.
    let copy = match crate::frameworks::using_builtin() {
        // SAFETY: the guest's buffer argument, null or an object.
        true => unsafe { corevideo::pixel_buffer::host_copy(buffer as usize as *const c_void) },
        false => None,
    };
    let image = copy.map_or(buffer, |copy| copy as usize as u64);
    let status = f(
        arguments.word(0)?,
        image,
        time_argument(&arguments, 2)?,
        time_argument(&arguments, 3)?,
        arguments.word(4)?,
        arguments.word(5)?,
        arguments.word(6)?,
    );
    if let Some(copy) = copy {
        // SAFETY: the reference `host_copy` returned; the encoder took its own.
        unsafe { corefoundation::api::CFRelease(copy) };
    }
    ctx.set_int_ret(status);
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
    ctx: &mut dyn GuestContext,
    mem: &mut dyn GuestMemory,
    callbacks: &dyn Callbacks,
) -> Result<()> {
    type SessionCreate = extern "C" fn(u64, u64, u64, u64, *const OutputCallbackRecord, u64) -> i32;
    // SAFETY: the declaration from VTDecompressionSession.h.
    let f = unsafe { entry::<SessionCreate>(symbol)? };
    let record = match ctx.arg(4) {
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
    let status = f(
        ctx.arg(0),
        ctx.arg(1),
        ctx.arg(2),
        ctx.arg(3),
        record_ptr,
        ctx.arg(5),
    );
    ctx.set_int_ret(status);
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
