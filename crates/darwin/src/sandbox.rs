//! The Seatbelt entry points a program confines itself with.
//!
//! A profile is refused: passed through to a Mac's own `libsandbox` it
//! confines this runtime with rules written for the guest's paths, which
//! breaks the runtime itself, and no other host has Seatbelt at all.
//!
//! Supporting them means bridging a profile to the host's own confinement:
//! on a Mac, `sandbox_init_with_parameters` itself with path parameters such
//! as `ALLOWED_DIR` rewritten to their host paths in the prefix; on Linux, a
//! seccomp filter (with Landlock for paths) assembled from the profile's rules.

use std::ffi::{CStr, CString, c_char, c_int};
use std::sync::atomic::{AtomicBool, Ordering};

use static_init::dynamic;

/// Report success without confining anything. Named so that setting it says
/// why it is not the default.
pub const UNSAFE_VAR: &str = "ROSEMARY_DISABLE_SANDBOX_SUPPORT_WARNING_THIS_IS_UNSAFE";

#[dynamic]
static UNENFORCED: bool = std::env::var_os(UNSAFE_VAR).is_some_and(|v| !v.is_empty() && v != "0");

/// Whether [`confine`] has told this process it is confined.
static CLAIMED: AtomicBool = AtomicBool::new(false);

/// Refuse a profile, or with [`UNSAFE_VAR`] set, warn and pretend.
///
/// # Safety
///
/// `errorbuf` is null or writable.
unsafe fn confine(entry: &str, errorbuf: *mut *mut c_char) -> c_int {
    if *UNENFORCED {
        eprintln!(
            "rosemary: WARNING: {entry} reported success WITHOUT CONFINING ANYTHING because \
             {UNSAFE_VAR} is set. This process runs without the sandbox it asked for; do not \
             open untrusted content with it."
        );
        CLAIMED.store(true, Ordering::Relaxed);
        return 0;
    }
    // SAFETY: the caller's obligation, unchanged.
    unsafe { refuse(entry, errorbuf) }
}

/// # Safety
///
/// As [`confine`].
unsafe fn refuse(entry: &str, errorbuf: *mut *mut c_char) -> c_int {
    let message = c"sandbox profiles are not supported by Rosemary";
    eprintln!(
        "rosemary: {entry}: refused - {}; set {UNSAFE_VAR}=1 to run unconfined",
        message.to_string_lossy()
    );
    if !errorbuf.is_null() {
        // SAFETY: a C string literal; the copy is the caller's to give to
        // `sandbox_free_error`.
        unsafe { errorbuf.write(libc::strdup(message.as_ptr())) };
    }
    -1
}

/// `int sandbox_init(const char *profile, uint64_t flags, char **errorbuf)`.
///
/// # Safety
///
/// As [`confine`].
pub unsafe extern "C" fn sandbox_init(
    _profile: *const c_char,
    _flags: u64,
    errorbuf: *mut *mut c_char,
) -> c_int {
    unsafe { confine("sandbox_init", errorbuf) }
}

/// `int sandbox_init_with_parameters(const char *profile, uint64_t flags,
/// const char *const parameters[], char **errorbuf)`.
///
/// # Safety
///
/// As [`confine`].
pub unsafe extern "C" fn sandbox_init_with_parameters(
    _profile: *const c_char,
    _flags: u64,
    _parameters: *const *const c_char,
    errorbuf: *mut *mut c_char,
) -> c_int {
    unsafe { confine("sandbox_init_with_parameters", errorbuf) }
}

/// `void sandbox_free_error(char *errorbuf)`, for the messages made above.
///
/// # Safety
///
/// `errorbuf` is null or a message one of these entry points made.
pub unsafe extern "C" fn sandbox_free_error(errorbuf: *mut c_char) {
    // SAFETY: allocated by `strdup` in `confine`.
    unsafe { libc::free(errorbuf.cast()) };
}

/// `int sandbox_check(pid_t, const char *operation, enum sandbox_filter_type, ...)`
///
/// With no operation, whether the process is confined at all: only this one
/// can be, and only by its own word. An operation is then always allowed.
///
/// # Safety
///
/// `operation` is null or a NUL-terminated string.
pub unsafe extern "C" fn sandbox_check(
    pid: libc::pid_t,
    operation: *const c_char,
    _filter: c_int,
) -> c_int {
    let this = pid == crate::process::getpid();
    c_int::from(operation.is_null() && this && CLAIMED.load(Ordering::Relaxed))
}

/// `sandbox_params_t`, the named parameters of a profile.
type Parameters = Vec<(CString, CString)>;

/// `struct sandbox_profile`, whose bytecode a program may keep and hand to
/// [`sandbox_apply`] in another process.
#[repr(C)]
pub struct Profile {
    builtin: *mut c_char,
    data: *mut u8,
    size: usize,
}

/// `sandbox_params_t sandbox_create_params(void)`
pub extern "C" fn sandbox_create_params() -> *mut Parameters {
    Box::into_raw(Box::default())
}

/// `int sandbox_set_param(sandbox_params_t, const char *key, const char *value)`
///
/// # Safety
///
/// `params` is from [`sandbox_create_params`]; both strings are NUL-terminated.
pub unsafe extern "C" fn sandbox_set_param(
    params: *mut Parameters,
    key: *const c_char,
    value: *const c_char,
) -> c_int {
    // SAFETY: the caller's obligations.
    unsafe {
        (*params).push((
            CStr::from_ptr(key).to_owned(),
            CStr::from_ptr(value).to_owned(),
        ));
    }
    0
}

/// `void sandbox_free_params(sandbox_params_t)`
///
/// # Safety
///
/// `params` is null or from [`sandbox_create_params`], and given up here.
pub unsafe extern "C" fn sandbox_free_params(params: *mut Parameters) {
    if !params.is_null() {
        // SAFETY: the caller's obligation.
        drop(unsafe { Box::from_raw(params) });
    }
}

/// `sandbox_profile_t sandbox_compile_string(const char *, sandbox_params_t,
/// char **error)`
///
/// Refused as applying it would be. With [`UNSAFE_VAR`] set, the "bytecode" is
/// the source itself, which only this module's [`sandbox_apply`] reads.
///
/// # Safety
///
/// `source` is a NUL-terminated string and `errorbuf` null or writable.
pub unsafe extern "C" fn sandbox_compile_string(
    source: *const c_char,
    _params: *mut Parameters,
    errorbuf: *mut *mut c_char,
) -> *mut Profile {
    if !*UNENFORCED {
        // SAFETY: the caller's obligation, unchanged.
        unsafe { refuse("sandbox_compile_string", errorbuf) };
        return std::ptr::null_mut();
    }
    // SAFETY: a NUL-terminated string, copied for `sandbox_free_profile`.
    let (data, size) = unsafe { (libc::strdup(source), libc::strlen(source)) };
    Box::into_raw(Box::new(Profile {
        builtin: std::ptr::null_mut(),
        data: data.cast(),
        size,
    }))
}

/// `void sandbox_free_profile(sandbox_profile_t)`
///
/// # Safety
///
/// `profile` is null or from [`sandbox_compile_string`], and given up here.
pub unsafe extern "C" fn sandbox_free_profile(profile: *mut Profile) {
    if !profile.is_null() {
        // SAFETY: the caller's obligation; `strdup` made the data.
        unsafe { libc::free(Box::from_raw(profile).data.cast()) };
    }
}

/// `int sandbox_apply(sandbox_profile_t)`
///
/// # Safety
///
/// As [`confine`].
pub unsafe extern "C" fn sandbox_apply(_profile: *const Profile) -> c_int {
    unsafe { confine("sandbox_apply", std::ptr::null_mut()) }
}

/// The class of an extension that lets its holder read a file.
static APP_SANDBOX_READ: &CStr = c"com.apple.app-sandbox.read";

/// The class of one that lets it write the file too.
static APP_SANDBOX_READ_WRITE: &CStr = c"com.apple.app-sandbox.read-write";

/// A `const char *const` a guest reads through its address.
#[repr(transparent)]
struct Text(*const c_char);

// SAFETY: a pointer to a string literal, which nothing writes.
unsafe impl Sync for Text {}

static READ: Text = Text(APP_SANDBOX_READ.as_ptr());
static READ_WRITE: Text = Text(APP_SANDBOX_READ_WRITE.as_ptr());

/// `char *sandbox_extension_issue_file(const char *class, const char *path,
/// uint32_t flags)`
///
/// Refused: a token widens the sandbox of the process that takes it, and none
/// has one.
pub extern "C" fn sandbox_extension_issue_file(
    _class: *const c_char,
    _path: *const c_char,
    _flags: u32,
) -> *mut c_char {
    crate::errno::set(libc::ENOTSUP);
    std::ptr::null_mut()
}

/// `int64_t sandbox_extension_consume(const char *token)`: no token is real.
pub extern "C" fn sandbox_extension_consume(_token: *const c_char) -> i64 {
    crate::errno::set(libc::EINVAL);
    -1
}

/// `int sandbox_extension_release(int64_t handle)`: nor is any handle.
pub extern "C" fn sandbox_extension_release(_handle: i64) -> c_int {
    crate::errno::set(libc::EINVAL);
    -1
}

exports::exports! {
    functions in crate::library::SYSTEM_SANDBOX {
        "sandbox_init" => sandbox_init,
        "sandbox_init_with_parameters" => sandbox_init_with_parameters,
        "sandbox_free_error" => sandbox_free_error,
        "sandbox_check" => sandbox_check,
        "sandbox_extension_issue_file" => sandbox_extension_issue_file,
        "sandbox_extension_consume" => sandbox_extension_consume,
        "sandbox_extension_release" => sandbox_extension_release,
    }
    functions in crate::library::SANDBOX {
        "sandbox_create_params" => sandbox_create_params,
        "sandbox_set_param" => sandbox_set_param,
        "sandbox_free_params" => sandbox_free_params,
        "sandbox_compile_string" => sandbox_compile_string,
        "sandbox_free_profile" => sandbox_free_profile,
        "sandbox_apply" => sandbox_apply,
    }
    data {
        "_APP_SANDBOX_READ" => &raw const READ as usize as u64,
        "_APP_SANDBOX_READ_WRITE" => &raw const READ_WRITE as usize as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_is_refused_with_a_message_to_free() {
        if *UNENFORCED {
            return;
        }
        let mut error = std::ptr::null_mut();
        // SAFETY: a C string profile and a writable out-parameter.
        let rc = unsafe {
            sandbox_init_with_parameters(c"(version 1)".as_ptr(), 0, std::ptr::null(), &mut error)
        };
        assert_eq!(rc, -1);
        assert!(!error.is_null());
        // SAFETY: the message just made.
        let text = unsafe { std::ffi::CStr::from_ptr(error) };
        assert!(text.to_bytes().starts_with(b"sandbox profiles"));
        unsafe { sandbox_free_error(error) };
    }
}
