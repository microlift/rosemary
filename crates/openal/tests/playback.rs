use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const AL_NO_ERROR: c_int = 0;
const AL_BUFFER: c_int = 0x1009;
const AL_SOURCE_STATE: c_int = 0x1010;
const AL_PLAYING: c_int = 0x1012;
const AL_STOPPED: c_int = 0x1014;
const AL_FORMAT_MONO16: c_int = 0x1101;
const RATE: c_int = 44100;

macro_rules! al {
    ($name:ident($($arg:ty),*) $(-> $ret:ty)?) => {{
        let address = openal::symbol(stringify!($name)).expect(stringify!($name));
        // Expanded both inside and outside the callers' own `unsafe`.
        #[allow(unused_unsafe)]
        // SAFETY: the prototype `al.h` and `alc.h` declare.
        unsafe {
            std::mem::transmute::<usize, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(address as usize)
        }
    }};
}

/// Runs `body` with a source on a current context, on SDL's silent device.
fn with_source(body: impl FnOnce(u32, u32)) {
    let device = al!(alcOpenDevice(*const c_char) -> *mut c_void);
    let create = al!(alcCreateContext(*mut c_void, *const c_int) -> *mut c_void);
    let current = al!(alcMakeContextCurrent(*mut c_void) -> u8);
    let generate_sources = al!(alGenSources(c_int, *mut u32));
    let generate_buffers = al!(alGenBuffers(c_int, *mut u32));
    // SAFETY: each out-parameter holds the one name asked for.
    unsafe {
        let device = device(std::ptr::null());
        assert!(!device.is_null());
        let context = create(device, std::ptr::null());
        assert!(!context.is_null());
        assert_eq!(current(context), 1);
        let (mut source, mut buffer) = (0, 0);
        generate_sources(1, &mut source);
        generate_buffers(1, &mut buffer);
        body(source, buffer);
        al!(alDeleteSources(c_int, *const u32))(1, &source);
        al!(alDeleteBuffers(c_int, *const u32))(1, &buffer);
        assert_eq!(al!(alGetError() -> c_int)(), AL_NO_ERROR);
        current(std::ptr::null_mut());
        al!(alcDestroyContext(*mut c_void))(context);
        assert_eq!(al!(alcCloseDevice(*mut c_void) -> u8)(device), 1);
    }
}

fn state(source: u32) -> c_int {
    let mut state = 0;
    // SAFETY: one writable integer.
    unsafe { al!(alGetSourcei(u32, c_int, *mut c_int))(source, AL_SOURCE_STATE, &mut state) };
    state
}

fn play_to_end(source: u32) {
    // SAFETY: a source of the current context.
    unsafe { al!(alSourcePlay(u32))(source) };
    assert_eq!(state(source), AL_PLAYING);
    let deadline = Instant::now() + Duration::from_secs(10);
    while state(source) != AL_STOPPED {
        assert!(Instant::now() < deadline, "the source never finished");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_played_buffer_runs_to_the_end() {
    if !sdl3::isolated::run_here_with_env(&[("SDL_AUDIO_DRIVER", "dummy")]) {
        return;
    }
    with_source(|source, buffer| {
        let samples = [0i16; RATE as usize / 20];
        // SAFETY: `samples` is as long as the size says, and AL copies it.
        unsafe {
            al!(alBufferData(u32, c_int, *const c_void, c_int, c_int))(
                buffer,
                AL_FORMAT_MONO16,
                samples.as_ptr().cast(),
                size_of_val(&samples) as c_int,
                RATE,
            );
            al!(alSourcei(u32, c_int, c_int))(source, AL_BUFFER, buffer as c_int);
        }
        play_to_end(source);
    });
}

static PULLS: AtomicUsize = AtomicUsize::new(0);

/// Silence once, then the end of the data.
unsafe extern "C" fn pull(_userdata: *mut c_void, data: *mut c_void, bytes: c_int) -> c_int {
    match PULLS.fetch_add(1, Ordering::SeqCst) {
        0 => {
            // SAFETY: `data` holds `bytes` bytes.
            unsafe { std::ptr::write_bytes(data.cast::<u8>(), 0, bytes as usize) };
            bytes
        }
        _ => 0,
    }
}

#[test]
fn a_callback_buffer_is_pulled_until_it_runs_short() {
    if !sdl3::isolated::run_here_with_env(&[("SDL_AUDIO_DRIVER", "dummy")]) {
        return;
    }
    with_source(|source, buffer| {
        type Pull = unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int;
        // SAFETY: `pull` is a static function and needs no userdata.
        unsafe {
            al!(alBufferCallbackSOFT(u32, c_int, c_int, Pull, *mut c_void))(
                buffer,
                AL_FORMAT_MONO16,
                RATE,
                pull,
                std::ptr::null_mut(),
            );
            al!(alSourcei(u32, c_int, c_int))(source, AL_BUFFER, buffer as c_int);
        }
        play_to_end(source);
        assert!(PULLS.load(Ordering::SeqCst) >= 2);
    });
}
