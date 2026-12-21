mod elf;
mod image;
mod macho;
mod object;

pub use image::register_all as register_images;

use std::sync::Mutex;

use static_init::dynamic;

/// The layout LLDB expects, from `JITLoaderGDB.cpp`:
///
/// ```c
/// struct jit_code_entry {
///     void *next_entry;
///     void *prev_entry;
///     const void *symfile_addr;
///     uint64_t symfile_size;
/// };
/// ```
#[repr(C)]
pub struct JitCodeEntry {
    pub next: *mut JitCodeEntry,
    pub prev: *mut JitCodeEntry,
    pub symfile_addr: *const u8,
    pub symfile_size: u64,
}

/// ```c
/// struct jit_descriptor {
///     uint32_t version;
///     uint32_t action_flag;
///     void *relevant_entry;
///     void *first_entry;
/// };
/// ```
#[repr(C)]
pub struct JitDescriptor {
    pub version: u32,
    pub action_flag: u32,
    pub relevant_entry: *mut JitCodeEntry,
    pub first_entry: *mut JitCodeEntry,
}

const JIT_NOACTION: u32 = 0;
const JIT_REGISTER_FN: u32 = 1;

/// LLDB finds this by name, as `eSymbolTypeData`, and reads it out of the
/// debuggee whenever the hook below fires.
#[unsafe(no_mangle)]
#[used]
pub static mut __jit_debug_descriptor: JitDescriptor = JitDescriptor {
    version: 1,
    action_flag: JIT_NOACTION,
    relevant_entry: std::ptr::null_mut(),
    first_entry: std::ptr::null_mut(),
};

/// LLDB puts a breakpoint on this symbol and examines the descriptor when it fires.
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn __jit_debug_register_code() {
    std::hint::black_box(());
}

/// Whether this module does anything, and the one place that says so out loud.
#[inline(always)]
pub fn enabled() -> bool {
    #[dynamic]
    static ENABLED: bool = {
        let on = std::env::var_os("ROSEMARY_LLDB").is_some_and(|value| {
            let value = value.to_string_lossy();
            !value.is_empty() && value != "0"
        });
        if on {
            // The plugin that reads the JIT interface is built on every
            // platform but constructed by default on all of them except macOS,
            // where nothing the debuggee does can make LLDB look.
            let setting = match cfg!(target_os = "macos") {
                true => {
                    "rosemary:   Its JIT loader is off by default on macOS, so LLDB \
                         needs this\nrosemary:   before any of it is visible:\n\
                         rosemary:     settings set plugin.jit-loader.gdb.enable on\n"
                }
                false => "",
            };
            eprintln!(
                "rosemary: publishing symbols to LLDB.\n{setting}"
            );
        }
        on
    };
    *ENABLED
}

static REGISTER: Mutex<()> = Mutex::new(());

/// Hand one finished symbol file to LLDB.
fn publish(file: Vec<u8>) {
    // LLDB needs the object to stay readable for as long as the entry is
    // registered, and entries are never withdrawn - a translation lives as long
    // as the process. So both are leaked, deliberately.
    let file = Box::leak(file.into_boxed_slice());

    let entry = Box::leak(Box::new(JitCodeEntry {
        next: std::ptr::null_mut(),
        prev: std::ptr::null_mut(),
        symfile_addr: file.as_ptr(),
        symfile_size: file.len() as u64,
    }));

    let _guard = REGISTER.lock().unwrap_or_else(|e| e.into_inner());

    // SAFETY:
    //
    // * `entry` and `file` are leaked, so their addresses stay valid.
    // * `REGISTER` serializes every mutation of the global list, which guest
    //   threads reach concurrently: a lift runs outside the code cache's lock.
    // * LLDB reads this state from the stop inside `__jit_debug_register_code`,
    //   so the list is consistent for the whole time it is observable.
    unsafe {
        let descriptor = &raw mut __jit_debug_descriptor;

        // Prepended, and kept.
        entry.next = (*descriptor).first_entry;
        if !entry.next.is_null() {
            (*entry.next).prev = entry;
        }
        (*descriptor).first_entry = entry;

        (*descriptor).relevant_entry = entry;
        (*descriptor).action_flag = JIT_REGISTER_FN;

        __jit_debug_register_code();

        (*descriptor).action_flag = JIT_NOACTION;
        (*descriptor).relevant_entry = std::ptr::null_mut();
    }
}

