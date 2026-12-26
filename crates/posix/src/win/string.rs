//! Memory, strings and numbers.
//!
//! What the C runtime has with the same meaning and layout is the C runtime's. What it
//! has with a 32-bit `long`, a 16-bit `wchar_t`, another name or another allocator is
//! written here.

use std::cell::Cell;
use std::ffi::CStr;
use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

pub use libmimalloc_sys::{
    mi_calloc as calloc, mi_free as free, mi_malloc as malloc, mi_realloc as realloc,
};

unsafe extern "C" {
    pub fn memchr(at: *const c_void, byte: c_int, len: size_t) -> *mut c_void;
    pub fn memcmp(a: *const c_void, b: *const c_void, len: size_t) -> c_int;
    pub fn memcpy(to: *mut c_void, from: *const c_void, len: size_t) -> *mut c_void;
    pub fn memmove(to: *mut c_void, from: *const c_void, len: size_t) -> *mut c_void;
    pub fn memset(at: *mut c_void, byte: c_int, len: size_t) -> *mut c_void;
    pub fn strcat(to: *mut c_char, from: *const c_char) -> *mut c_char;
    pub fn strchr(text: *const c_char, byte: c_int) -> *mut c_char;
    pub fn strcmp(a: *const c_char, b: *const c_char) -> c_int;
    pub fn strcpy(to: *mut c_char, from: *const c_char) -> *mut c_char;
    pub fn strcspn(text: *const c_char, set: *const c_char) -> size_t;
    pub fn strlen(text: *const c_char) -> size_t;
    pub fn strncat(to: *mut c_char, from: *const c_char, len: size_t) -> *mut c_char;
    pub fn strncmp(a: *const c_char, b: *const c_char, len: size_t) -> c_int;
    pub fn strncpy(to: *mut c_char, from: *const c_char, len: size_t) -> *mut c_char;
    pub fn strnlen(text: *const c_char, len: size_t) -> size_t;
    pub fn strpbrk(text: *const c_char, set: *const c_char) -> *mut c_char;
    pub fn strrchr(text: *const c_char, byte: c_int) -> *mut c_char;
    pub fn strspn(text: *const c_char, set: *const c_char) -> size_t;
    pub fn strstr(text: *const c_char, wanted: *const c_char) -> *mut c_char;
    pub fn bsearch(
        key: *const c_void,
        base: *const c_void,
        count: size_t,
        size: size_t,
        compare: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> c_int>,
    ) -> *mut c_void;
    pub fn qsort(
        base: *mut c_void,
        count: size_t,
        size: size_t,
        compare: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> c_int>,
    );
}

unsafe extern "C" {
    fn _strtoi64(text: *const c_char, end: *mut *mut c_char, base: c_int) -> i64;
    fn _strtoui64(text: *const c_char, end: *mut *mut c_char, base: c_int) -> u64;
    fn _errno() -> *mut c_int;
}

pub unsafe extern "C" fn posix_memalign(
    out: *mut *mut c_void,
    align: size_t,
    size: size_t,
) -> c_int {
    // SAFETY: the caller's object.
    unsafe { libmimalloc_sys::mi_posix_memalign(out, align, size) }
}

pub unsafe extern "C" fn aligned_alloc(align: size_t, size: size_t) -> *mut c_void {
    // SAFETY: any sizes; a bad alignment is refused.
    unsafe { libmimalloc_sys::mi_aligned_alloc(align, size) }
}

pub unsafe extern "C" fn malloc_usable_size(block: *mut c_void) -> size_t {
    // SAFETY: null or a block of this allocator's.
    unsafe { libmimalloc_sys::mi_usable_size(block) }
}

pub unsafe extern "C" fn strdup(text: *const c_char) -> *mut c_char {
    // SAFETY: the caller's string.
    super::path::duplicate(unsafe { CStr::from_ptr(text) }.to_bytes())
}

pub unsafe extern "C" fn strndup(text: *const c_char, len: size_t) -> *mut c_char {
    // SAFETY: the caller's string, read no further than its NUL or `len`.
    super::path::duplicate(unsafe { std::slice::from_raw_parts(text.cast(), strnlen(text, len)) })
}

pub unsafe extern "C" fn bcmp(a: *const c_void, b: *const c_void, len: size_t) -> c_int {
    // SAFETY: the caller's buffers.
    unsafe { memcmp(a, b, len) }
}

pub unsafe extern "C" fn bcopy(from: *const c_void, to: *mut c_void, len: size_t) {
    // SAFETY: the caller's buffers.
    unsafe { memmove(to, from, len) };
}

pub unsafe extern "C" fn index(text: *const c_char, byte: c_int) -> *mut c_char {
    // SAFETY: the caller's string.
    unsafe { strchr(text, byte) }
}

pub unsafe extern "C" fn rindex(text: *const c_char, byte: c_int) -> *mut c_char {
    // SAFETY: the caller's string.
    unsafe { strrchr(text, byte) }
}

pub unsafe extern "C" fn strtok_r(
    text: *mut c_char,
    set: *const c_char,
    save: *mut *mut c_char,
) -> *mut c_char {
    // SAFETY: the caller's strings, and the place it keeps between calls.
    unsafe {
        let mut at = if text.is_null() { *save } else { text };
        if at.is_null() {
            return at;
        }
        at = at.add(strspn(at, set));
        if *at == 0 {
            *save = at;
            return std::ptr::null_mut();
        }
        let end = at.add(strcspn(at, set));
        *save = end;
        if *end != 0 {
            *end = 0;
            *save = end.add(1);
        }
        at
    }
}

pub unsafe extern "C" fn strtok(text: *mut c_char, set: *const c_char) -> *mut c_char {
    thread_local! {
        static SAVE: Cell<*mut c_char> = const { Cell::new(std::ptr::null_mut()) };
    }
    // SAFETY: the caller's strings.
    SAVE.with(|save| unsafe { strtok_r(text, set, save.as_ptr()) })
}

/// The first difference between two strings of at most `len` bytes, ignoring case.
///
/// # Safety
/// Both must be NUL-terminated or `len` long.
unsafe fn compare_folded(a: *const c_char, b: *const c_char, len: usize) -> c_int {
    for i in 0..len {
        // SAFETY: neither string has ended yet.
        let (x, y) = unsafe { (*a.add(i) as u8, *b.add(i) as u8) };
        let (x, y) = (x.to_ascii_lowercase(), y.to_ascii_lowercase());
        if x != y || x == 0 {
            return c_int::from(x) - c_int::from(y);
        }
    }
    0
}

pub unsafe extern "C" fn strcasecmp(a: *const c_char, b: *const c_char) -> c_int {
    // SAFETY: the caller's strings.
    unsafe { compare_folded(a, b, usize::MAX) }
}

pub unsafe extern "C" fn strncasecmp(a: *const c_char, b: *const c_char, len: size_t) -> c_int {
    // SAFETY: the caller's strings.
    unsafe { compare_folded(a, b, len) }
}

/// Runs one of the C runtime's functions, whose `errno` is its own.
fn with_runtime_errno<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: this thread's `errno` in the C runtime.
    unsafe {
        *_errno() = 0;
        let out = f();
        if *_errno() != 0 {
            // `ERANGE` and `EINVAL`, which have the same values here.
            errno::set(*_errno());
        }
        out
    }
}

pub unsafe extern "C" fn strtoll(text: *const c_char, end: *mut *mut c_char, base: c_int) -> i64 {
    // SAFETY: the caller's string.
    with_runtime_errno(|| unsafe { _strtoi64(text, end, base) })
}

pub unsafe extern "C" fn strtoull(text: *const c_char, end: *mut *mut c_char, base: c_int) -> u64 {
    // SAFETY: the caller's string.
    with_runtime_errno(|| unsafe { _strtoui64(text, end, base) })
}

pub unsafe extern "C" fn strtol(text: *const c_char, end: *mut *mut c_char, base: c_int) -> c_long {
    // SAFETY: the caller's string.
    unsafe { strtoll(text, end, base) }
}

pub unsafe extern "C" fn strtoul(
    text: *const c_char,
    end: *mut *mut c_char,
    base: c_int,
) -> c_ulong {
    // SAFETY: the caller's string.
    unsafe { strtoull(text, end, base) }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct div_t {
    pub quot: c_int,
    pub rem: c_int,
}

pub unsafe extern "C" fn div(a: c_int, b: c_int) -> div_t {
    div_t {
        quot: a.wrapping_div(b),
        rem: a.wrapping_rem(b),
    }
}

static SEED: AtomicU32 = AtomicU32::new(1);

/// The "minimal standard" generator of Park and Miller, over `0..=RAND_MAX`.
fn minimal_standard(seed: u32) -> u32 {
    const MULTIPLIER: u64 = 16807;
    const MODULUS: u64 = 0x7fff_ffff;
    let seed = u64::from(seed) % MODULUS;
    (seed.max(1) * MULTIPLIER % MODULUS) as u32
}

pub unsafe extern "C" fn rand() -> c_int {
    match SEED.try_update(Ordering::Relaxed, Ordering::Relaxed, |seed| {
        Some(minimal_standard(seed))
    }) {
        Ok(seed) | Err(seed) => minimal_standard(seed) as c_int,
    }
}

pub unsafe extern "C" fn srand(seed: c_uint) {
    SEED.store(seed, Ordering::Relaxed);
}

pub unsafe extern "C" fn strerror(errno: c_int) -> *mut c_char {
    errno::message(errno).as_ptr().cast_mut()
}

/// The form POSIX describes, which answers a status.
pub unsafe extern "C" fn strerror_r(errno: c_int, out: *mut c_char, size: size_t) -> c_int {
    // SAFETY: the caller's buffer.
    match unsafe { super::path::copy_out(errno::message(errno).to_bytes(), out, size) } {
        Ok(()) => 0,
        Err(errno) => errno,
    }
}

unsafe extern "C" {
    #[link_name = "strtod"]
    fn runtime_strtod(text: *const c_char, end: *mut *mut c_char) -> f64;
    #[link_name = "strtof"]
    fn runtime_strtof(text: *const c_char, end: *mut *mut c_char) -> f32;
}

pub unsafe extern "C" fn strtod(text: *const c_char, end: *mut *mut c_char) -> f64 {
    // SAFETY: the caller's string.
    with_runtime_errno(|| unsafe { runtime_strtod(text, end) })
}

pub unsafe extern "C" fn strtof(text: *const c_char, end: *mut *mut c_char) -> f32 {
    // SAFETY: the caller's string.
    with_runtime_errno(|| unsafe { runtime_strtof(text, end) })
}

pub unsafe extern "C" fn strlcpy(to: *mut c_char, from: *const c_char, size: size_t) -> size_t {
    // SAFETY: the caller's string, and a buffer of `size` bytes.
    unsafe {
        let len = strlen(from);
        if let Some(room) = size.checked_sub(1) {
            let copied = len.min(room);
            std::ptr::copy_nonoverlapping(from, to, copied);
            *to.add(copied) = 0;
        }
        len
    }
}

pub unsafe extern "C" fn strlcat(to: *mut c_char, from: *const c_char, size: size_t) -> size_t {
    // SAFETY: the caller's string, and a buffer of `size` bytes that holds another.
    unsafe {
        let len = strnlen(to, size);
        len + strlcpy(to.add(len), from, size - len)
    }
}

pub unsafe extern "C" fn stpcpy(to: *mut c_char, from: *const c_char) -> *mut c_char {
    // SAFETY: the caller's string, and a buffer with room for it.
    unsafe {
        let len = strlen(from);
        std::ptr::copy_nonoverlapping(from, to, len + 1);
        to.add(len)
    }
}

pub unsafe extern "C" fn __stpcpy_chk(
    to: *mut c_char,
    from: *const c_char,
    size: size_t,
) -> *mut c_char {
    // SAFETY: the caller's string, copied only where it fits.
    unsafe {
        if strlen(from) >= size {
            overflowed();
        }
        stpcpy(to, from)
    }
}

pub unsafe extern "C" fn __strncat_chk(
    to: *mut c_char,
    from: *const c_char,
    len: size_t,
    size: size_t,
) -> *mut c_char {
    // SAFETY: the caller's strings, joined only where they fit.
    unsafe {
        if strlen(to) + strnlen(from, len) >= size {
            overflowed();
        }
        strncat(to, from, len)
    }
}

fn overflowed() -> ! {
    eprintln!("*** buffer overflow detected ***: terminated");
    // SAFETY: it asks nothing of its caller.
    unsafe { abort() }
}

pub unsafe extern "C" fn strsep(text: *mut *mut c_char, set: *const c_char) -> *mut c_char {
    // SAFETY: the caller's strings.
    unsafe {
        let start = *text;
        if !start.is_null() {
            let end = start.add(strcspn(start, set));
            *text = match std::mem::replace(&mut *end, 0) {
                0 => std::ptr::null_mut(),
                _ => end.add(1),
            };
        }
        start
    }
}

pub unsafe extern "C" fn strcasestr(text: *const c_char, wanted: *const c_char) -> *mut c_char {
    // SAFETY: the caller's strings, neither read past its NUL.
    unsafe {
        let len = strlen(wanted);
        let last = match strlen(text).checked_sub(len) {
            Some(last) => last,
            None => return std::ptr::null_mut(),
        };
        (0..=last)
            .map(|start| text.add(start))
            .find(|&at| compare_folded(at, wanted, len) == 0)
            .map_or(std::ptr::null_mut(), <*const c_char>::cast_mut)
    }
}

pub unsafe extern "C" fn memmem(
    text: *const c_void,
    len: size_t,
    wanted: *const c_void,
    wanted_len: size_t,
) -> *mut c_void {
    if wanted_len == 0 {
        return text.cast_mut();
    }
    // SAFETY: the caller's buffers.
    let (bytes, wanted) = unsafe {
        (
            std::slice::from_raw_parts(text.cast::<u8>(), len),
            std::slice::from_raw_parts(wanted.cast::<u8>(), wanted_len),
        )
    };
    let found = bytes
        .windows(wanted_len)
        .position(|window| window == wanted);
    found.map_or(std::ptr::null_mut(), |at| {
        text.wrapping_byte_add(at).cast_mut()
    })
}

pub unsafe extern "C" fn swab(from: *const c_void, to: *mut c_void, len: ssize_t) {
    let (from, to) = (from.cast::<[u8; 2]>(), to.cast::<[u8; 2]>());
    for pair in 0..len.max(0) as usize / 2 {
        // SAFETY: the caller's buffers, both `len` bytes.
        unsafe {
            let [a, b] = *from.add(pair);
            *to.add(pair) = [b, a];
        }
    }
}

pub unsafe extern "C" fn strncasecmp_l(
    a: *const c_char,
    b: *const c_char,
    len: size_t,
    _: locale_t,
) -> c_int {
    // SAFETY: the caller's strings. Case is ASCII's in either locale.
    unsafe { strncasecmp(a, b, len) }
}

/// The last component of `path`, which it is cut down to in place.
pub unsafe extern "C" fn basename(path: *mut c_char) -> *mut c_char {
    // SAFETY: the caller's string, only shortened.
    unsafe {
        if path.is_null() || *path == 0 {
            return c".".as_ptr().cast_mut();
        }
        let mut end = strlen(path);
        while end > 1 && *path.add(end - 1) == b'/' as c_char {
            end -= 1;
            *path.add(end) = 0;
        }
        match strrchr(path, c_int::from(b'/')) {
            slash if slash.is_null() || *slash.add(1) == 0 => path,
            slash => slash.add(1),
        }
    }
}

/// What is above the last component of `path`, which it is cut down to in place.
pub unsafe extern "C" fn dirname(path: *mut c_char) -> *mut c_char {
    const SLASH: c_char = b'/' as c_char;
    // SAFETY: the caller's string, only shortened.
    unsafe {
        let dot = c".".as_ptr().cast_mut();
        if path.is_null() || *path == 0 {
            return dot;
        }
        let mut end = strlen(path);
        let mut strip = |slashes: bool| {
            while end > 0 && (*path.add(end - 1) == SLASH) == slashes {
                end -= 1;
            }
            end
        };
        if strip(true) != 0 && strip(false) == 0 {
            return dot;
        }
        let end = strip(true).max(1);
        *path.add(end) = 0;
        path
    }
}

pub unsafe extern "C" fn rand_r(seed: *mut c_uint) -> c_int {
    // SAFETY: the caller's object.
    unsafe {
        *seed = minimal_standard(*seed);
        *seed as c_int
    }
}

/// glibc's additive feedback generator: each number is the sum of the ones 3 and 31
/// before it.
struct Additive {
    state: [u32; Additive::LONG],
    next: usize,
}

impl Additive {
    const LONG: usize = 31;
    const SHORT: usize = 3;
    const DISCARDED: usize = 310;

    fn new(seed: u32) -> Additive {
        const MULTIPLIER: i64 = 16807;
        const MODULUS: i64 = 0x7fff_ffff;
        let mut last = i64::from(seed.max(1) as i32);
        let mut first = true;
        let mut generator = Additive {
            state: std::array::from_fn(|_| {
                if !std::mem::take(&mut first) {
                    last = (last * MULTIPLIER % MODULUS + MODULUS) % MODULUS;
                }
                last as u32
            }),
            next: 0,
        };
        for _ in 0..Self::DISCARDED {
            generator.step();
        }
        generator
    }

    fn step(&mut self) -> u32 {
        let before = self.state[(self.next + Self::LONG - Self::SHORT) % Self::LONG];
        let value = self.state[self.next].wrapping_add(before);
        self.state[self.next] = value;
        self.next = (self.next + 1) % Self::LONG;
        value >> 1
    }
}

static ADDITIVE: super::lock::Mutex<Option<Additive>> = super::lock::Mutex::new(None);

pub unsafe extern "C" fn random() -> c_long {
    let mut generator = ADDITIVE.lock();
    c_long::from(generator.get_or_insert_with(|| Additive::new(1)).step())
}

pub unsafe extern "C" fn srandom(seed: c_uint) {
    *ADDITIVE.lock() = Some(Additive::new(seed));
}

pub unsafe extern "C" fn getentropy(out: *mut c_void, len: size_t) -> c_int {
    const MOST: usize = 256;
    let result = match len > MOST {
        true => Err(EIO),
        // SAFETY: the caller's buffer.
        false => super::file::random_bytes(unsafe {
            std::slice::from_raw_parts_mut(out.cast::<u8>(), len)
        }),
    };
    errno::status(result)
}

pub unsafe extern "C" fn arc4random_uniform(bound: u32) -> u32 {
    // Numbers below this would make some remainders likelier than others.
    let least = bound.wrapping_neg().checked_rem(bound).unwrap_or(0);
    loop {
        let mut bytes = [0; 4];
        if super::file::random_bytes(&mut bytes).is_err() {
            no_entropy();
        }
        let value = u32::from_ne_bytes(bytes);
        if value >= least {
            return value.checked_rem(bound).unwrap_or(0);
        }
    }
}

/// Without random numbers there is no safe answer to give.
fn no_entropy() -> ! {
    eprintln!("Fatal: cannot get entropy for arc4random");
    // SAFETY: it asks nothing of its caller.
    unsafe { abort() }
}
