//! Seatbelt: `libsystem_sandbox`, and the profile compiler in `libsandbox`.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io;
use std::path::PathBuf;
use std::ptr;
use std::sync::OnceLock;

use crate::sandbox::{Profile, Subject};

/// `SANDBOX_CHECK_NO_REPORT`
const NO_REPORT: c_int = 0x4000_0000;

unsafe extern "C" {
    fn sandbox_check(pid: libc::pid_t, operation: *const c_char, filter: c_int, ...) -> c_int;
    fn sandbox_free_error(error: *mut c_char);
    fn sandbox_extension_issue_file(
        class: *const c_char,
        path: *const c_char,
        flags: u32,
    ) -> *mut c_char;
    fn sandbox_extension_consume(token: *const c_char) -> i64;
    fn sandbox_extension_release(handle: i64) -> c_int;
    fn _dyld_image_count() -> u32;
    fn _dyld_get_image_name(image: u32) -> *const c_char;
}

/// `struct sandbox_profile`
#[repr(C)]
struct Compiled {
    builtin: *const c_char,
    data: *const u8,
    size: usize,
}

/// The entry points of `libsandbox`, which the SDK has no stub of.
struct Library {
    create_params: unsafe extern "C" fn() -> *mut c_void,
    set_param: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    free_params: unsafe extern "C" fn(*mut c_void),
    compile_string:
        unsafe extern "C" fn(*const c_char, *mut c_void, *mut *mut c_char) -> *mut Compiled,
    free_profile: unsafe extern "C" fn(*mut Compiled),
    apply: unsafe extern "C" fn(*const Compiled) -> c_int,
}

fn library() -> Option<&'static Library> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            // SAFETY: a system library, whose symbols have the types above.
            unsafe {
                let handle = libc::dlopen(c"/usr/lib/libsandbox.1.dylib".as_ptr(), libc::RTLD_NOW);
                if handle.is_null() {
                    return None;
                }
                let symbol = |name: &CStr| {
                    let address = libc::dlsym(handle, name.as_ptr());
                    (!address.is_null()).then_some(address)
                };
                Some(Library {
                    create_params: std::mem::transmute(symbol(c"sandbox_create_params")?),
                    set_param: std::mem::transmute(symbol(c"sandbox_set_param")?),
                    free_params: std::mem::transmute(symbol(c"sandbox_free_params")?),
                    compile_string: std::mem::transmute(symbol(c"sandbox_compile_string")?),
                    free_profile: std::mem::transmute(symbol(c"sandbox_free_profile")?),
                    apply: std::mem::transmute(symbol(c"sandbox_apply")?),
                })
            }
        })
        .as_ref()
}

pub fn compile(source: &CStr, parameters: &[(CString, CString)]) -> Result<Profile, Vec<u8>> {
    let library = library().ok_or(b"libsandbox is missing".as_slice())?;
    // SAFETY: NUL-terminated strings that outlive the calls, and objects the
    // library made, each freed once.
    unsafe {
        let params = (library.create_params)();
        for (key, value) in parameters {
            (library.set_param)(params, key.as_ptr(), value.as_ptr());
        }
        let mut error = ptr::null_mut();
        let compiled = (library.compile_string)(source.as_ptr(), params, &mut error);
        (library.free_params)(params);
        if compiled.is_null() {
            let message = match error.is_null() {
                true => b"the profile did not compile".to_vec(),
                false => CStr::from_ptr(error).to_bytes().to_vec(),
            };
            sandbox_free_error(error);
            return Err(message);
        }
        let profile = Profile {
            builtin: (!(*compiled).builtin.is_null())
                .then(|| CStr::from_ptr((*compiled).builtin).to_owned()),
            bytecode: std::slice::from_raw_parts((*compiled).data, (*compiled).size).to_vec(),
        };
        (library.free_profile)(compiled);
        Ok(profile)
    }
}

pub fn apply(profile: &Profile) -> io::Result<()> {
    let library = library().ok_or(io::ErrorKind::Unsupported)?;
    let compiled = Compiled {
        builtin: profile
            .builtin
            .as_ref()
            .map_or(ptr::null(), |name| name.as_ptr()),
        data: profile.bytecode.as_ptr(),
        size: profile.bytecode.len(),
    };
    // SAFETY: a profile that outlives the call, which copies it to the kernel.
    match unsafe { (library.apply)(&compiled) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn denies(pid: i32, operation: Option<&CStr>, subject: Option<(Subject, &CStr)>) -> bool {
    let operation = operation.map_or(ptr::null(), CStr::as_ptr);
    // SAFETY: NUL-terminated strings, and the one argument each filter takes.
    unsafe {
        match subject {
            Some((subject, name)) => {
                sandbox_check(pid, operation, subject as c_int | NO_REPORT, name.as_ptr()) != 0
            }
            None => sandbox_check(pid, operation, NO_REPORT) != 0,
        }
    }
}

pub fn issue_file(class: &CStr, path: &CStr, flags: u32) -> io::Result<CString> {
    // SAFETY: NUL-terminated strings; the token is ours to free.
    unsafe {
        let token = sandbox_extension_issue_file(class.as_ptr(), path.as_ptr(), flags);
        if token.is_null() {
            return Err(io::Error::last_os_error());
        }
        let copy = CStr::from_ptr(token).to_owned();
        libc::free(token.cast());
        Ok(copy)
    }
}

pub fn consume(token: &CStr) -> io::Result<i64> {
    // SAFETY: a NUL-terminated string.
    match unsafe { sandbox_extension_consume(token.as_ptr()) } {
        -1 => Err(io::Error::last_os_error()),
        handle => Ok(handle),
    }
}

pub fn release(handle: i64) -> io::Result<()> {
    // SAFETY: a number the kernel checks.
    match unsafe { sandbox_extension_release(handle) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn libraries() -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: an index past the last image, which one may be if another thread
    // unloads one, names nothing.
    (1..unsafe { _dyld_image_count() })
        .map(|image| unsafe { _dyld_get_image_name(image) })
        .filter(|name| !name.is_null())
        // SAFETY: a C string dyld keeps for as long as the image is loaded.
        .map(|name| unsafe { CStr::from_ptr(name) }.to_bytes())
        .filter(|name| !name.starts_with(b"/usr/lib/") && !name.starts_with(b"/System/"))
        .map(|name| PathBuf::from(std::ffi::OsStr::from_bytes(name)))
        .collect()
}
