use std::cell::Cell;
use std::ffi::c_void;
use std::sync::Arc;

use crate::Unit;

/// `kAudioFormatLinearPCM`.
const FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");

/// `AudioFormatFlags`, the four an output stream can carry.
pub(crate) mod flags {
    pub const IS_FLOAT: u32 = 1 << 0;
    pub const IS_BIG_ENDIAN: u32 = 1 << 1;
    pub const IS_SIGNED_INTEGER: u32 = 1 << 2;
    pub const IS_PACKED: u32 = 1 << 3;
    pub const IS_NON_INTERLEAVED: u32 = 1 << 5;
}

/// `AudioStreamBasicDescription`. Forty bytes, and the layout is ABI.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    pub sample_rate: f64,
    pub format_id: u32,
    pub format_flags: u32,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub bytes_per_frame: u32,
    pub channels_per_frame: u32,
    pub bits_per_channel: u32,
    pub reserved: u32,
}

const _: () = assert!(size_of::<Format>() == 40);

/// What a unit reports before a guest sets anything: `AudioUnit`'s canonical
/// format, which is what every unit's scopes start at on Apple's.
///
/// Canonical means **non-interleaved** 32-bit float - one buffer per channel,
/// and so `mBytesPerFrame` and `mBytesPerPacket` of four, counting one channel.
/// That is not cosmetic. A program builds its own descriptions by reading a
/// unit's and editing it, and then does its arithmetic in the units the answer
/// implied: a packet is four bytes because a packet is one channel's sample.
/// Answering with an interleaved eight-byte description has such a program
/// asking a converter for twice the packets its buffer holds, and writing the
/// short fills over each other - which plays as the audio it wrote, torn into
/// halving pieces.
impl Default for Format {
    fn default() -> Self {
        Format {
            sample_rate: 44100.0,
            format_id: FORMAT_LINEAR_PCM,
            format_flags: flags::IS_FLOAT | flags::IS_PACKED | flags::IS_NON_INTERLEAVED,
            bytes_per_packet: 4,
            frames_per_packet: 1,
            bytes_per_frame: 4,
            channels_per_frame: 2,
            bits_per_channel: 32,
            reserved: 0,
        }
    }
}

impl Format {
    /// Whether the callback fills one buffer per channel rather than one
    /// interleaved buffer, which changes what `render` has to build.
    pub fn non_interleaved(&self) -> bool {
        self.format_flags & flags::IS_NON_INTERLEAVED != 0
    }

    /// Whether the samples are native-endian 32-bit floats, which is the one
    /// layout [`crate::render`] can mix without converting.
    pub fn is_float32(&self) -> bool {
        self.format_id == FORMAT_LINEAR_PCM
            && self.format_flags & flags::IS_FLOAT != 0
            && self.format_flags & flags::IS_BIG_ENDIAN == 0
            && self.bits_per_channel == 32
    }

    /// Bytes in one frame of the buffer the callback fills.
    ///
    /// For a non-interleaved format `mBytesPerFrame` counts *one* channel, which
    /// is the header's rule and not a quirk of this runtime.
    pub fn bytes_per_frame(&self) -> usize {
        self.bytes_per_frame as usize
    }
}

/// The SDL spec a format asks for, or `None` for one SDL cannot name.
///
/// Refused rather than approximated. A format this converted silently - a
/// big-endian stream, or 24-bit samples - would play as noise, and the guest
/// checked the return value of `AudioUnitSetProperty` precisely so that it
/// would not have to.
pub fn sdl_spec(format: &Format) -> Option<sdl3::AudioSpec> {
    if format.format_id != FORMAT_LINEAR_PCM {
        return None;
    }
    if format.format_flags & flags::IS_BIG_ENDIAN != 0 {
        return None;
    }
    if format.sample_rate <= 0.0 || format.channels_per_frame == 0 {
        return None;
    }
    let sdl_format = match (
        format.format_flags & flags::IS_FLOAT != 0,
        format.bits_per_channel,
    ) {
        (true, 32) => sdl3::audio::format::F32,
        (false, 16) if format.format_flags & flags::IS_SIGNED_INTEGER != 0 => {
            sdl3::audio::format::S16
        }
        _ => return None,
    };
    Some(sdl3::AudioSpec {
        format: sdl_format,
        channels: format.channels_per_frame as i32,
        freq: format.sample_rate as i32,
    })
}

/// Open the device for `unit`, paused.
///
/// `handle` is the unit's own, and is what SDL hands back to the callback - so
/// one callback serves every unit and none of them has to outlive the table.
pub fn open(unit: &mut Unit, spec: sdl3::AudioSpec, handle: *mut c_void) -> bool {
    // SAFETY: `crate::render::feed` has the callback's prototype, and `handle`
    // is a key into a table that outlives the process rather than a borrow.
    let stream = unsafe { sdl3::audio::open_playback(spec, Some(crate::render::feed), handle) };
    match stream {
        Some(stream) => {
            unit.stream = Some(Stream::new(stream));
            true
        }
        None => false,
    }
}

thread_local! {
    /// Whether this thread is SDL's, inside one of a unit's callbacks.
    static IN_CALLBACK: Cell<bool> = const { Cell::new(false) };
}

/// Marks this thread as inside a unit's callback until dropped.
pub(crate) struct CallbackScope(());

impl CallbackScope {
    pub(crate) fn enter() -> CallbackScope {
        IN_CALLBACK.set(true);
        CallbackScope(())
    }
}

impl Drop for CallbackScope {
    fn drop(&mut self) {
        IN_CALLBACK.set(false);
    }
}

/// A stream a unit opened, destroyed with its last user.
///
/// None of its calls, nor dropping it, may be made with the unit's lock held:
/// SDL waits for a callback in flight, which takes it.
pub(crate) struct Stream(sdl3::AudioStream);

// SAFETY: SDL's audio stream calls lock the stream or its device, and may be
// made on any thread.
unsafe impl Send for Stream {}
// SAFETY: as above.
unsafe impl Sync for Stream {}

impl Stream {
    pub(crate) fn new(stream: sdl3::AudioStream) -> Arc<Stream> {
        Arc::new(Stream(stream))
    }

    /// Whether `held` is the stream SDL calls `stream`.
    pub(crate) fn is(held: &Option<Arc<Stream>>, stream: sdl3::AudioStream) -> bool {
        held.as_ref().is_some_and(|held| held.0 == stream)
    }

    pub(crate) fn resume(&self) {
        // SAFETY: a stream this crate opened, alive for as long as `self`.
        unsafe { sdl3::audio::resume(self.0) };
    }

    /// Returns once no callback of the stream is running, unless it is called
    /// from one.
    pub(crate) fn pause(&self) {
        // SAFETY: as in `resume`.
        unsafe { sdl3::audio::pause(self.0) };
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: the last user is gone.
        unsafe { destroy(self.0) };
    }
}

/// Destroy a stream once no callback is inside it.
///
/// # Safety
///
/// Nothing else may use the stream, and no lock its callback takes may be held.
unsafe fn destroy(stream: sdl3::AudioStream) {
    if !IN_CALLBACK.get() {
        // SAFETY: the caller's obligation.
        unsafe { sdl3::audio::destroy(stream) };
        return;
    }
    // A guest disposing a unit from a render callback. SDL would free the
    // stream it is still reading and wait for this very thread, so another one
    // waits for the callback to return.
    let stream = stream as usize;
    std::thread::spawn(move || {
        // SAFETY: as above.
        unsafe { sdl3::audio::destroy(stream as sdl3::AudioStream) };
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The canonical format is the one Apple's units report, and a program
    /// reads it to size its own buffers: one buffer per channel, four bytes to
    /// a frame of it.
    #[test]
    fn the_default_is_the_audio_unit_canonical_format() {
        let canonical = Format::default();
        assert!(canonical.is_float32());
        assert!(canonical.non_interleaved());
        assert_eq!(canonical.bytes_per_frame, 4);
        assert_eq!(canonical.bytes_per_packet, 4);
        assert_eq!(canonical.frames_per_packet, 1);
        assert_eq!(canonical.channels_per_frame, 2);
    }

    #[test]
    fn the_canonical_formats_map_and_the_rest_are_refused() {
        let canonical = Format::default();
        assert_eq!(
            sdl_spec(&canonical),
            Some(sdl3::AudioSpec {
                format: sdl3::audio::format::F32,
                channels: 2,
                freq: 44100,
            })
        );

        let s16 = Format {
            format_flags: flags::IS_SIGNED_INTEGER,
            bits_per_channel: 16,
            bytes_per_frame: 4,
            bytes_per_packet: 4,
            ..canonical
        };
        assert_eq!(
            sdl_spec(&s16).map(|s| s.format),
            Some(sdl3::audio::format::S16)
        );

        // Each of these plays as noise if it is converted rather than refused.
        for bad in [
            Format {
                format_flags: flags::IS_FLOAT | flags::IS_BIG_ENDIAN,
                ..canonical
            },
            Format {
                bits_per_channel: 24,
                format_flags: flags::IS_SIGNED_INTEGER,
                ..canonical
            },
            Format {
                format_id: u32::from_be_bytes(*b"aac "),
                ..canonical
            },
            Format {
                sample_rate: 0.0,
                ..canonical
            },
            Format {
                channels_per_frame: 0,
                ..canonical
            },
        ] {
            assert_eq!(sdl_spec(&bad), None, "{bad:?}");
        }
    }
}
