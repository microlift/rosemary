//! zlib, where the host has none a guest could use: C's `long` is half as wide on
//! Windows, and `z_stream` counts in it.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};

use zlib_rs::{
    Deflate, DeflateConfig, DeflateFlush, Inflate, InflateError, InflateFlush, Method, Status,
    Strategy,
};

const Z_OK: c_int = 0;
const Z_STREAM_END: c_int = 1;
const Z_NEED_DICT: c_int = 2;
const Z_STREAM_ERROR: c_int = -2;
const Z_DATA_ERROR: c_int = -3;
const Z_BUF_ERROR: c_int = -5;
const Z_VERSION_ERROR: c_int = -6;
const Z_DEFLATED: c_int = 8;
const Z_BEST_COMPRESSION: c_int = 9;
const Z_DEFAULT_COMPRESSION: c_int = -1;

const MAX_WINDOW_BITS: c_int = 15;
const MAX_MEMORY_LEVEL: c_int = 9;
const DEFAULT_MEMORY_LEVEL: c_int = 8;
/// Added to a window size: read or write gzip's header.
const GZIP: c_int = 16;
/// Added to a window size: read whichever header is there.
const ANY_HEADER: c_int = 32;
/// The byte gzip's header starts with, which zlib's does not.
const GZIP_MAGIC: u8 = 0x1f;

const VERSION: &CStr = c"1.3.1";

/// `z_stream`, as Darwin lays it out.
#[repr(C)]
pub struct Stream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: u64,
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: u64,
    msg: *const c_char,
    state: *mut State,
    /// Not used: a stream's state is this module's own allocation.
    zalloc: usize,
    zfree: usize,
    opaque: *mut c_void,
    data_type: c_int,
    adler: u64,
    reserved: u64,
}

/// What a header says its data is checked with.
#[derive(Clone, Copy, PartialEq)]
enum Check {
    None,
    Adler32,
    Crc32,
    /// Not known until the header is read.
    Either,
}

impl Check {
    fn of(window_bits: c_int) -> Self {
        match window_bits {
            ..0 => Check::None,
            bits if bits >= ANY_HEADER => Check::Either,
            bits if bits >= GZIP => Check::Crc32,
            _ => Check::Adler32,
        }
    }

    fn start(self) -> u64 {
        match self {
            Check::Adler32 => 1,
            _ => 0,
        }
    }

    fn update(self, value: u64, data: &[u8]) -> u64 {
        match self {
            Check::Adler32 => zlib_rs::adler32::adler32(value as u32, data).into(),
            Check::Crc32 => zlib_rs::crc32::crc32(value as u32, data).into(),
            Check::None | Check::Either => value,
        }
    }
}

enum Coder {
    Deflate(Deflate),
    Inflate(Inflate),
}

pub struct State {
    coder: Coder,
    window_bits: c_int,
    check: Check,
}

impl State {
    fn inflate(window_bits: c_int) -> Self {
        State {
            coder: Coder::Inflate(Inflate::new(
                window_bits >= 0,
                window_bits.unsigned_abs() as u8,
            )),
            window_bits,
            check: Check::of(window_bits),
        }
    }
}

/// # Safety
///
/// `data` is null, or `length` bytes that can be read.
unsafe fn input<'a>(data: *const u8, length: usize) -> &'a [u8] {
    match data.is_null() {
        true => &[],
        // SAFETY: the caller's obligation.
        false => unsafe { std::slice::from_raw_parts(data, length) },
    }
}

/// # Safety
///
/// As [`input`], for writing.
unsafe fn output<'a>(data: *mut u8, length: usize) -> &'a mut [u8] {
    match data.is_null() {
        true => &mut [],
        // SAFETY: the caller's obligation.
        false => unsafe { std::slice::from_raw_parts_mut(data, length) },
    }
}

/// Gives `stream` its state.
///
/// # Safety
///
/// `stream` is null or the caller's own.
unsafe fn start(
    stream: *mut Stream,
    version: *const c_char,
    size: c_int,
    state: impl FnOnce() -> Option<State>,
) -> c_int {
    // SAFETY: a string's first byte.
    if version.is_null()
        || unsafe { *version } != VERSION.to_bytes()[0] as c_char
        || size != size_of::<Stream>() as c_int
    {
        return Z_VERSION_ERROR;
    }
    // SAFETY: the caller's obligation.
    let Some(stream) = (unsafe { stream.as_mut() }) else {
        return Z_STREAM_ERROR;
    };
    let Some(state) = state() else {
        return Z_STREAM_ERROR;
    };
    begin(stream, &state);
    stream.state = Box::into_raw(Box::new(state));
    Z_OK
}

fn begin(stream: &mut Stream, state: &State) {
    stream.total_in = 0;
    stream.total_out = 0;
    stream.msg = std::ptr::null();
    stream.adler = state.check.start();
}

pub unsafe extern "C" fn deflate_init2(
    stream: *mut Stream,
    level: c_int,
    method: c_int,
    window_bits: c_int,
    memory_level: c_int,
    strategy: c_int,
    version: *const c_char,
    size: c_int,
) -> c_int {
    let state = || {
        let size = match window_bits {
            ..0 => -window_bits,
            bits if bits > MAX_WINDOW_BITS => bits - GZIP,
            bits => bits,
        };
        let strategy = Strategy::try_from(strategy).ok()?;
        let sound = method == Z_DEFLATED
            && (8..=MAX_WINDOW_BITS).contains(&size)
            // A raw stream cannot have the window zlib widens this to.
            && (size != 8 || window_bits == 8)
            && (1..=MAX_MEMORY_LEVEL).contains(&memory_level)
            && (Z_DEFAULT_COMPRESSION..=Z_BEST_COMPRESSION).contains(&level);
        sound.then(|| State {
            coder: Coder::Deflate(Deflate::new_with_config(DeflateConfig {
                level,
                method: Method::Deflated,
                window_bits,
                mem_level: memory_level,
                strategy,
            })),
            window_bits,
            check: Check::of(window_bits),
        })
    };
    // SAFETY: the caller's obligations.
    unsafe { start(stream, version, size, state) }
}

pub unsafe extern "C" fn deflate_init(
    stream: *mut Stream,
    level: c_int,
    version: *const c_char,
    size: c_int,
) -> c_int {
    // SAFETY: the caller's obligations.
    unsafe {
        deflate_init2(
            stream,
            level,
            Z_DEFLATED,
            MAX_WINDOW_BITS,
            DEFAULT_MEMORY_LEVEL,
            Strategy::Default as c_int,
            version,
            size,
        )
    }
}

pub unsafe extern "C" fn inflate_init2(
    stream: *mut Stream,
    window_bits: c_int,
    version: *const c_char,
    size: c_int,
) -> c_int {
    let state = || {
        let size = match window_bits {
            ..0 => -window_bits,
            bits if bits >= ANY_HEADER => bits - ANY_HEADER,
            bits if bits >= GZIP => bits - GZIP,
            bits => bits,
        };
        // Zero takes the size from the header.
        let sound = (8..=MAX_WINDOW_BITS).contains(&size) || (size == 0 && window_bits >= 0);
        sound.then(|| State::inflate(window_bits))
    };
    // SAFETY: the caller's obligations.
    unsafe { start(stream, version, size, state) }
}

pub unsafe extern "C" fn inflate_init(
    stream: *mut Stream,
    version: *const c_char,
    size: c_int,
) -> c_int {
    // SAFETY: the caller's obligations.
    unsafe { inflate_init2(stream, MAX_WINDOW_BITS, version, size) }
}

/// Runs `step` over what `stream` has to read and room to write, and moves it on. The
/// status is `step`'s, or an error's code.
///
/// # Safety
///
/// `stream` is null or one an `Init` function was given.
unsafe fn advance(
    stream: *mut Stream,
    step: impl FnOnce(&mut Coder, &[u8], &mut [u8]) -> Option<c_int>,
) -> c_int {
    // SAFETY: the caller's obligation.
    let Some(stream) = (unsafe { stream.as_mut() }) else {
        return Z_STREAM_ERROR;
    };
    // SAFETY: `start`'s, or null.
    let Some(state) = (unsafe { stream.state.as_mut() }) else {
        return Z_STREAM_ERROR;
    };
    if stream.next_out.is_null() || (stream.avail_in != 0 && stream.next_in.is_null()) {
        return Z_STREAM_ERROR;
    }
    // SAFETY: what the stream says of its buffers.
    let (from, to) = unsafe {
        (
            input(stream.next_in, stream.avail_in as usize),
            output(stream.next_out, stream.avail_out as usize),
        )
    };
    if state.check == Check::Either
        && let Some(&first) = from.first()
    {
        state.check = match first {
            GZIP_MAGIC => Check::Crc32,
            _ => Check::Adler32,
        };
        stream.adler = state.check.start();
    }
    let before = state.coder.totals();
    let Some(status) = step(&mut state.coder, from, to) else {
        return Z_STREAM_ERROR;
    };
    let after = state.coder.totals();
    let (read, written) = ((after.0 - before.0) as usize, (after.1 - before.1) as usize);
    stream.adler = match state.coder {
        Coder::Deflate(_) => state.check.update(stream.adler, &from[..read]),
        Coder::Inflate(_) => state.check.update(stream.adler, &to[..written]),
    };
    stream.next_in = stream.next_in.wrapping_add(read);
    stream.next_out = stream.next_out.wrapping_add(written);
    stream.avail_in -= read as c_uint;
    stream.avail_out -= written as c_uint;
    stream.total_in += read as u64;
    stream.total_out += written as u64;
    if status < 0 && status != Z_BUF_ERROR {
        stream.msg = z_error(status);
    }
    status
}

impl Coder {
    /// The bytes read and written so far.
    fn totals(&self) -> (u64, u64) {
        match self {
            Coder::Deflate(coder) => (coder.total_in(), coder.total_out()),
            Coder::Inflate(coder) => (coder.total_in(), coder.total_out()),
        }
    }
}

fn code(status: Status) -> c_int {
    match status {
        Status::Ok => Z_OK,
        Status::BufError => Z_BUF_ERROR,
        Status::StreamEnd => Z_STREAM_END,
    }
}

pub unsafe extern "C" fn deflate(stream: *mut Stream, flush: c_int) -> c_int {
    // SAFETY: the caller's obligations.
    unsafe {
        advance(stream, |coder, from, to| {
            let (Coder::Deflate(coder), Ok(flush)) = (coder, DeflateFlush::try_from(flush)) else {
                return None;
            };
            Some(match coder.compress(from, to, flush) {
                Ok(status) => code(status),
                Err(error) => error as c_int,
            })
        })
    }
}

pub unsafe extern "C" fn inflate(stream: *mut Stream, flush: c_int) -> c_int {
    let mut dictionary = None;
    // SAFETY: the caller's obligations.
    let status = unsafe {
        advance(stream, |coder, from, to| {
            let (Coder::Inflate(coder), Ok(flush)) = (coder, InflateFlush::try_from(flush)) else {
                return None;
            };
            Some(match coder.decompress(from, to, flush) {
                Ok(status) => code(status),
                Err(InflateError::NeedDict { dict_id }) => {
                    dictionary = Some(dict_id);
                    Z_NEED_DICT
                }
                Err(InflateError::StreamError) => Z_STREAM_ERROR,
                Err(InflateError::DataError) => Z_DATA_ERROR,
                Err(InflateError::MemError) => Z_MEM_ERROR,
            })
        })
    };
    if let Some(id) = dictionary {
        // SAFETY: `advance` found it to be a stream.
        unsafe { (*stream).adler = id.into() };
    }
    status
}

const Z_MEM_ERROR: c_int = -4;

/// Starts `stream` over if its state is of the kind `restart` takes.
///
/// # Safety
///
/// As [`advance`].
unsafe fn reset(stream: *mut Stream, restart: impl FnOnce(&mut State) -> bool) -> c_int {
    // SAFETY: the caller's obligation.
    unsafe {
        let Some(stream) = stream.as_mut() else {
            return Z_STREAM_ERROR;
        };
        match stream.state.as_mut() {
            Some(state) => {
                if !restart(state) {
                    return Z_STREAM_ERROR;
                }
                begin(stream, state);
                Z_OK
            }
            None => Z_STREAM_ERROR,
        }
    }
}

pub unsafe extern "C" fn deflate_reset(stream: *mut Stream) -> c_int {
    // SAFETY: the caller's obligations.
    unsafe {
        reset(stream, |state| match &mut state.coder {
            Coder::Deflate(coder) => {
                coder.reset();
                true
            }
            Coder::Inflate(_) => false,
        })
    }
}

pub unsafe extern "C" fn inflate_reset(stream: *mut Stream) -> c_int {
    // SAFETY: the caller's obligations.
    unsafe {
        reset(stream, |state| {
            let ours = matches!(state.coder, Coder::Inflate(_));
            if ours {
                *state = State::inflate(state.window_bits);
            }
            ours
        })
    }
}

/// Both `End` functions.
pub unsafe extern "C" fn end(stream: *mut Stream) -> c_int {
    // SAFETY: the caller's obligations; the state is `start`'s, and dropped once.
    unsafe {
        match stream.as_mut() {
            Some(stream) if !stream.state.is_null() => {
                drop(Box::from_raw(std::mem::replace(
                    &mut stream.state,
                    std::ptr::null_mut(),
                )));
                Z_OK
            }
            _ => Z_STREAM_ERROR,
        }
    }
}

pub unsafe extern "C" fn compress(
    to: *mut u8,
    to_length: *mut u64,
    from: *const u8,
    from_length: u64,
) -> c_int {
    // SAFETY: the caller's buffers.
    let (from, to) = unsafe {
        (
            input(from, from_length as usize),
            output(to, *to_length as usize),
        )
    };
    let mut coder = Deflate::new(Z_DEFAULT_COMPRESSION, true, MAX_WINDOW_BITS as u8);
    let status = coder.compress(from, to, DeflateFlush::Finish);
    // SAFETY: as above.
    unsafe { *to_length = coder.total_out() };
    match status {
        Ok(Status::StreamEnd) => Z_OK,
        Ok(_) => Z_BUF_ERROR,
        Err(error) => error as c_int,
    }
}

pub unsafe extern "C" fn uncompress(
    to: *mut u8,
    to_length: *mut u64,
    from: *const u8,
    from_length: u64,
) -> c_int {
    // SAFETY: the caller's buffers.
    let (from, to) = unsafe {
        (
            input(from, from_length as usize),
            output(to, *to_length as usize),
        )
    };
    let full = to.len() as u64;
    let mut coder = Inflate::new(true, MAX_WINDOW_BITS as u8);
    let status = coder.decompress(from, to, InflateFlush::Finish);
    // SAFETY: as above.
    unsafe { *to_length = coder.total_out() };
    match status {
        Ok(Status::StreamEnd) => Z_OK,
        // The room ran out, or the data did.
        Ok(_) if coder.total_out() == full => Z_BUF_ERROR,
        Err(InflateError::MemError) => Z_MEM_ERROR,
        Ok(_) | Err(_) => Z_DATA_ERROR,
    }
}

pub unsafe extern "C" fn adler32(value: u64, data: *const u8, length: c_uint) -> u64 {
    if data.is_null() {
        return Check::Adler32.start();
    }
    // SAFETY: the caller's buffer.
    Check::Adler32.update(value, unsafe { input(data, length as usize) })
}

pub unsafe extern "C" fn crc32(value: u64, data: *const u8, length: c_uint) -> u64 {
    if data.is_null() {
        return Check::Crc32.start();
    }
    // SAFETY: the caller's buffer.
    Check::Crc32.update(value, unsafe { input(data, length as usize) })
}

pub extern "C" fn z_error(status: c_int) -> *const c_char {
    match status {
        Z_NEED_DICT => c"need dictionary",
        Z_STREAM_END => c"stream end",
        -1 => c"file error",
        Z_STREAM_ERROR => c"stream error",
        Z_DATA_ERROR => c"data error",
        Z_MEM_ERROR => c"insufficient memory",
        Z_BUF_ERROR => c"buffer error",
        Z_VERSION_ERROR => c"incompatible version",
        _ => c"",
    }
    .as_ptr()
}

pub extern "C" fn zlib_version() -> *const c_char {
    VERSION.as_ptr()
}

exports::exports! {
    functions {
        "adler32" => adler32,
        "compress" => compress,
        "crc32" => crc32,
        "deflate" => deflate,
        "deflateEnd" => end,
        "deflateInit2_" => deflate_init2,
        "deflateInit_" => deflate_init,
        "deflateReset" => deflate_reset,
        "inflate" => inflate,
        "inflateEnd" => end,
        "inflateInit2_" => inflate_init2,
        "inflateInit_" => inflate_init,
        "inflateReset" => inflate_reset,
        "uncompress" => uncompress,
        "zError" => z_error,
        "zlibVersion" => zlib_version,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream() -> Stream {
        // SAFETY: every field may be zero.
        unsafe { std::mem::zeroed() }
    }

    const SIZE: c_int = size_of::<Stream>() as c_int;

    /// `text` through both directions with `window_bits`, a few bytes of room at a time.
    fn round_trip(text: &[u8], window_bits: c_int, read_bits: c_int) -> (Vec<u8>, u64, u64) {
        let (mut packed, mut unpacked) = (Vec::new(), Vec::new());
        let mut room = [0; 7];
        // SAFETY: streams and buffers of this function's own.
        unsafe {
            let mut out = stream();
            let version = VERSION.as_ptr();
            assert_eq!(
                deflate_init2(&mut out, 6, Z_DEFLATED, window_bits, 8, 0, version, SIZE),
                Z_OK
            );
            out.next_in = text.as_ptr();
            out.avail_in = text.len() as c_uint;
            loop {
                out.next_out = room.as_mut_ptr();
                out.avail_out = room.len() as c_uint;
                let status = deflate(&mut out, DeflateFlush::Finish as c_int);
                packed.extend_from_slice(&room[..room.len() - out.avail_out as usize]);
                if status == Z_STREAM_END {
                    break;
                }
                assert_eq!(status, Z_OK);
            }
            assert_eq!(end(&mut out), Z_OK);

            let mut back = stream();
            assert_eq!(inflate_init2(&mut back, read_bits, version, SIZE), Z_OK);
            back.next_in = packed.as_ptr();
            back.avail_in = packed.len() as c_uint;
            loop {
                back.next_out = room.as_mut_ptr();
                back.avail_out = room.len() as c_uint;
                let status = inflate(&mut back, InflateFlush::NoFlush as c_int);
                unpacked.extend_from_slice(&room[..room.len() - back.avail_out as usize]);
                if status == Z_STREAM_END {
                    break;
                }
                assert_eq!(status, Z_OK);
            }
            assert_eq!(back.total_out, text.len() as u64);
            assert_eq!(end(&mut back), Z_OK);
            (unpacked, out.adler, back.adler)
        }
    }

    #[test]
    fn each_kind_of_stream_comes_back_with_its_checksum() {
        let text = b"scatter gather scatter gather scatter".repeat(20);
        for (write, read) in [(15, 15), (31, 31), (31, 47), (15, 47), (-15, -15)] {
            let (back, sent, received) = round_trip(&text, write, read);
            assert_eq!(back, text, "{write} {read}");
            assert_eq!(sent, received, "{write} {read}");
        }
    }

    #[test]
    fn a_stream_of_another_size_is_refused() {
        // SAFETY: a stream of this function's own.
        let status = unsafe { inflate_init(&mut stream(), VERSION.as_ptr(), SIZE - 8) };
        assert_eq!(status, Z_VERSION_ERROR);
    }

    #[test]
    fn too_little_room_is_not_bad_data() {
        let text = [7u8; 500];
        let (mut packed, mut length) = ([0; 100], 100);
        let (mut back, mut room) = ([0; 100], 100);
        // SAFETY: buffers of this function's own, with their lengths.
        unsafe {
            assert_eq!(
                compress(packed.as_mut_ptr(), &mut length, text.as_ptr(), 500),
                Z_OK
            );
            assert_eq!(
                uncompress(back.as_mut_ptr(), &mut room, packed.as_ptr(), length),
                Z_BUF_ERROR
            );
            assert_eq!(
                uncompress(back.as_mut_ptr(), &mut room, packed.as_ptr(), length - 5),
                Z_BUF_ERROR
            );
            let mut enough = [0; 600];
            let mut room = 600;
            assert_eq!(
                uncompress(enough.as_mut_ptr(), &mut room, packed.as_ptr(), length - 5),
                Z_DATA_ERROR
            );
        }
    }
}
