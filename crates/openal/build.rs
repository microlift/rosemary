//! Builds MojoAL against SDL3's headers without linking SDL3: this tree loads it
//! at run time, so each entry point MojoAL calls goes through a pointer that
//! [`load`](src/lib.rs) fills in.

use std::fmt::Write;
use std::path::PathBuf;

/// Every SDL function `mojoal.c` references. A missing one fails the link.
const SDL_ENTRY_POINTS: &[&str] = &[
    "SDL_AddAtomicInt",
    "SDL_AddEventWatch",
    "SDL_ClearAudioStream",
    "SDL_CompareAndSwapAtomicInt",
    "SDL_CompareAndSwapAtomicPointer",
    "SDL_CreateAudioStream",
    "SDL_CreateMutex",
    "SDL_DestroyAudioStream",
    "SDL_FlushAudioStream",
    "SDL_GetAtomicInt",
    "SDL_GetAtomicPointer",
    "SDL_GetAudioDeviceFormat",
    "SDL_GetAudioDeviceName",
    "SDL_GetAudioPlaybackDevices",
    "SDL_GetAudioRecordingDevices",
    "SDL_GetAudioStreamAvailable",
    "SDL_GetAudioStreamData",
    "SDL_GetAudioStreamDevice",
    "SDL_GetAudioStreamFormat",
    "SDL_GetAudioStreamQueued",
    "SDL_GetSIMDAlignment",
    "SDL_GetTLS",
    "SDL_HasNEON",
    "SDL_HasSSE",
    "SDL_Init",
    "SDL_InitSubSystem",
    "SDL_LockAudioStream",
    "SDL_LockMutex",
    "SDL_OpenAudioDeviceStream",
    "SDL_PauseAudioStreamDevice",
    "SDL_PutAudioStreamData",
    "SDL_PutAudioStreamDataNoCopy",
    "SDL_QuitSubSystem",
    "SDL_RemoveEventWatch",
    "SDL_ResumeAudioStreamDevice",
    "SDL_SetAtomicInt",
    "SDL_SetAtomicPointer",
    "SDL_SetAudioStreamFormat",
    "SDL_SetAudioStreamFrequencyRatio",
    "SDL_SetTLS",
    "SDL_UnlockAudioStream",
    "SDL_UnlockMutex",
    "SDL_acosf",
    "SDL_aligned_alloc",
    "SDL_aligned_free",
    "SDL_calloc",
    "SDL_cosf",
    "SDL_floorf",
    "SDL_free",
    "SDL_malloc",
    "SDL_powf",
    "SDL_realloc",
    "SDL_sinf",
    "SDL_sqrtf",
    "SDL_strcasecmp",
    "SDL_strcmp",
    "SDL_strdup",
    "SDL_strlcpy",
    "SDL_strlen",
];

fn main() {
    println!("cargo:rerun-if-changed=mojoal");

    // SDL's headers are all this takes. One Mac's serve both of its architectures, and
    // anyone's serve Windows, so pkg-config need not be set up for cross-compiling.
    let is = |name, system| std::env::var(name).is_ok_and(|triple| triple.contains(system));
    if is("HOST", "-apple-") && is("TARGET", "-apple-") || is("TARGET", "-windows-") {
        // SAFETY: a build script is single-threaded here.
        unsafe { std::env::set_var("PKG_CONFIG_ALLOW_CROSS", "1") };
    }

    // Headers only: no link directive may reach the final binary.
    let sdl = pkg_config::Config::new()
        .atleast_version("3.4.0")
        .cargo_metadata(false)
        .probe("sdl3")
        .expect("MojoAL needs SDL3's development headers, found through pkg-config");

    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let mut header = String::from("#include <SDL3/SDL.h>\n#include <SDL3/SDL_intrin.h>\n");
    let mut source = header.clone();
    let mut loads = String::new();
    for name in SDL_ENTRY_POINTS {
        // The type is taken before the name is redirected.
        writeln!(
            header,
            "extern __typeof__({name}) *rosemary_{name};\n#undef {name}\n#define {name} rosemary_{name}"
        )
        .unwrap();
        writeln!(source, "__typeof__({name}) *rosemary_{name};").unwrap();
        writeln!(
            loads,
            "    if (!(rosemary_{name} = (__typeof__({name}) *) lookup(\"{name}\"))) return \"{name}\";"
        )
        .unwrap();
    }
    write!(
        source,
        "const char *rosemary_mojoal_load(void *(*lookup)(const char *))\n{{\n{loads}    return 0;\n}}\n"
    )
    .unwrap();
    std::fs::write(out.join("rosemary_sdl.h"), header).expect("write the SDL header");
    let loader = out.join("rosemary_sdl.c");
    std::fs::write(&loader, source).expect("write the SDL loader");

    cc::Build::new()
        .include("mojoal")
        .include("mojoal/AL")
        .include(&out)
        .includes(&sdl.include_paths)
        // SDL_assert would call into SDL by a name the loader does not cover.
        .define("SDL_ASSERT_LEVEL", "1")
        .warnings(false)
        .file("mojoal/mojoal.c")
        .file(loader)
        .compile("mojoal");
}
