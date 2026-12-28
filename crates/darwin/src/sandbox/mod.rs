//! The Seatbelt entry points a program confines itself with.
//!
//! On a Mac the guest's profile becomes one for the host's kernel, with each
//! path, service and object in it named as the host knows it: [`profile`] runs
//! it through the host's own compiler, [`names`] translates, and [`runtime`]
//! adds what this runtime needs inside. The compiled profile is the host's, so
//! a guest may keep it and hand it to another process of its own.
//!
//! No other host has Seatbelt, and a profile is refused there. Supporting them
//! would mean assembling the host's own confinement from the profile's rules:
//! on Linux, a seccomp filter with Landlock for paths.

#[cfg(target_os = "macos")]
mod names;
#[cfg(target_os = "macos")]
mod profile;
#[cfg(target_os = "macos")]
mod regex;
#[cfg(target_os = "macos")]
mod runtime;

use std::ffi::{CStr, CString, c_char, c_int};
use std::sync::atomic::{AtomicBool, Ordering};

use libc::os::error::ErrorExt;
use starnix::sandbox::{self as host, Subject};
use static_init::dynamic;

/// Report success without confining anything. Named so that setting it says
/// why it is not the default.
pub const UNSAFE_VAR: &str = "ROSEMARY_DISABLE_SANDBOX_SUPPORT_WARNING_THIS_IS_UNSAFE";

#[dynamic]
static UNENFORCED: bool = std::env::var_os(UNSAFE_VAR).is_some_and(|v| !v.is_empty() && v != "0");

/// Whether [`pretend`] has told this process it is confined.
static CLAIMED: AtomicBool = AtomicBool::new(false);

fn pretend(entry: &str) {
    eprintln!(
        "rosemary: WARNING: {entry} reported success WITHOUT CONFINING ANYTHING because \
         {UNSAFE_VAR} is set. This process runs without the sandbox it asked for; do not \
         open untrusted content with it."
    );
    CLAIMED.store(true, Ordering::Relaxed);
}

/// Where the host keeps the profiles that others import.
const HOST_PROFILES: [&str; 2] = ["/System/Library/Sandbox/Profiles/", "/usr/share/sandbox/"];

/// The file a profile loads as `name`: the prefix's, or the host's own where
/// the prefix has none, as those describe the host's services.
fn file(name: &str) -> std::path::PathBuf {
    let path = prefix::ns::host_path(name);
    match HOST_PROFILES.iter().any(|dir| name.starts_with(dir)) && !path.exists() {
        true => name.into(),
        false => path,
    }
}

/// Leave `message` for the guest to give to [`sandbox_free_error`].
///
/// # Safety
///
/// `errorbuf` is null or writable.
unsafe fn report(message: &[u8], errorbuf: *mut *mut c_char) {
    if !errorbuf.is_null() {
        let text = CString::new(message.split(|&b| b == 0).next().unwrap_or_default())
            .expect("cut at the first NUL");
        // SAFETY: a C string, and an out-parameter by contract.
        unsafe { errorbuf.write(libc::strdup(text.as_ptr())) };
    }
}

/// The guest's profile for the host's kernel, or the message for the guest.
fn translate(
    entry: &str,
    source: &CStr,
    parameters: &[(CString, CString)],
) -> Result<host::Profile, Vec<u8>> {
    #[cfg(target_os = "macos")]
    let compiled = profile::compile(source, parameters, &runtime::Runtime::current());
    #[cfg(not(target_os = "macos"))]
    let compiled = host::compile(source, parameters);
    compiled.inspect_err(|message| {
        eprintln!(
            "rosemary: {entry}: refused - {}; {UNSAFE_VAR}=1 would run it unconfined",
            String::from_utf8_lossy(message).trim_end()
        );
    })
}

/// Confine this process by `profile`.
fn enforce(profile: &host::Profile) -> std::io::Result<()> {
    crate::images::finish_reading();
    host::apply(profile)
}

/// Compile `source` and confine this process by it.
///
/// # Safety
///
/// `errorbuf` is null or writable.
unsafe fn confine(
    entry: &str,
    source: &CStr,
    parameters: &[(CString, CString)],
    errorbuf: *mut *mut c_char,
) -> c_int {
    if *UNENFORCED {
        pretend(entry);
        return 0;
    }
    let outcome = translate(entry, source, parameters).and_then(|profile| {
        enforce(&profile).map_err(|error| format!("{entry}: {error}").into_bytes())
    });
    match outcome {
        Ok(()) => 0,
        Err(message) => {
            // SAFETY: the caller's obligation, unchanged.
            unsafe { report(&message, errorbuf) };
            -1
        }
    }
}

/// `SANDBOX_NAMED`: the profile is the name of one of [`NAMED`].
const SANDBOX_NAMED: u64 = 1;

/// The profiles that `<sandbox.h>` names, by the string each constant holds.
const NAMED: [(&CStr, &CStr); 5] = [
    (
        c"no-internet",
        c"(version 1)(allow default)(deny network* (local ip) (remote ip))",
    ),
    (c"no-network", c"(version 1)(allow default)(deny network*)"),
    (
        c"no-write",
        c"(version 1)(allow default)(deny file-write*)(allow file-write* (subpath \"/dev\"))",
    ),
    (
        c"no-write-except-temporary",
        c"(version 1)(allow default)(deny file-write*)(allow file-write* (subpath \"/dev\") \
          (subpath \"/private/tmp\") (subpath \"/private/var/tmp\") \
          (regex #\"^/private/var/folders/[^/]+/[^/]+/[TC]($|/)\"))",
    ),
    (c"pure-computation", c"(version 1)(deny default)"),
];

/// `int sandbox_init(const char *profile, uint64_t flags, char **errorbuf)`.
///
/// # Safety
///
/// `profile` is a NUL-terminated string and `errorbuf` null or writable.
pub unsafe extern "C" fn sandbox_init(
    profile: *const c_char,
    flags: u64,
    errorbuf: *mut *mut c_char,
) -> c_int {
    // SAFETY: the caller's obligations, unchanged.
    unsafe { init("sandbox_init", profile, flags, &[], errorbuf) }
}

/// # Safety
///
/// As [`sandbox_init`].
unsafe fn init(
    entry: &str,
    profile: *const c_char,
    flags: u64,
    parameters: &[(CString, CString)],
    errorbuf: *mut *mut c_char,
) -> c_int {
    // SAFETY: the caller's NUL-terminated string.
    let profile = unsafe { CStr::from_ptr(profile) };
    let source = match flags {
        0 => Some(profile),
        SANDBOX_NAMED => NAMED
            .iter()
            .find(|(name, _)| *name == profile)
            .map(|&(_, source)| source),
        _ => None,
    };
    let Some(source) = source else {
        let message = format!("{entry}: no such profile: {}", profile.to_string_lossy());
        // SAFETY: the caller's out-parameter.
        unsafe { report(message.as_bytes(), errorbuf) };
        return -1;
    };
    // SAFETY: the caller's obligation, unchanged.
    unsafe { confine(entry, source, parameters, errorbuf) }
}

/// `int sandbox_init_with_parameters(const char *profile, uint64_t flags,
/// const char *const parameters[], char **errorbuf)`.
///
/// # Safety
///
/// As [`sandbox_init`]; `parameters` is null or a null-terminated list of
/// strings, each name followed by its value.
pub unsafe extern "C" fn sandbox_init_with_parameters(
    profile: *const c_char,
    flags: u64,
    parameters: *const *const c_char,
    errorbuf: *mut *mut c_char,
) -> c_int {
    let mut pairs = Vec::new();
    // SAFETY: the caller's obligations: the list is read up to its null.
    unsafe {
        let mut at = parameters;
        while !at.is_null() && !(*at).is_null() && !(*at.add(1)).is_null() {
            pairs.push((
                CStr::from_ptr(*at).to_owned(),
                CStr::from_ptr(*at.add(1)).to_owned(),
            ));
            at = at.add(2);
        }
        init(
            "sandbox_init_with_parameters",
            profile,
            flags,
            &pairs,
            errorbuf,
        )
    }
}

/// `void sandbox_free_error(char *errorbuf)`, for the messages made above.
///
/// # Safety
///
/// `errorbuf` is null or a message one of these entry points made.
pub unsafe extern "C" fn sandbox_free_error(errorbuf: *mut c_char) {
    // SAFETY: allocated by `strdup` in `report`.
    unsafe { libc::free(errorbuf.cast()) };
}

/// The types of `enum sandbox_filter_type` that name something, less its flags.
const FILTER_TYPE: c_int = 0xff;
const FILTER_NONE: c_int = 0;
const FILTER_PATH: c_int = 1;
const FILTER_GLOBAL_NAME: c_int = 2;
const FILTER_LOCAL_NAME: c_int = 3;

/// `int sandbox_check(pid_t, const char *operation, enum sandbox_filter_type,
/// ...)`, called with the one argument any type of filter takes.
///
/// With no operation, whether the process is confined at all.
///
/// # Safety
///
/// `operation` is null or a NUL-terminated string, and so is `subject` when
/// `filter` says there is one.
pub unsafe extern "C" fn sandbox_check(
    pid: libc::pid_t,
    operation: *const c_char,
    filter: c_int,
    subject: *const c_char,
) -> c_int {
    if *UNENFORCED {
        let this = pid == crate::process::getpid();
        return c_int::from(operation.is_null() && this && CLAIMED.load(Ordering::Relaxed));
    }
    let pid = crate::process::host_pid(pid);
    if operation.is_null() {
        return c_int::from(host::confined(pid));
    }
    // SAFETY: the caller's strings.
    let (operation, subject) = unsafe {
        let subject = match filter & FILTER_TYPE {
            FILTER_NONE => None,
            FILTER_PATH | FILTER_GLOBAL_NAME | FILTER_LOCAL_NAME if !subject.is_null() => {
                Some(CStr::from_ptr(subject))
            }
            // The kernel's answer for one it does not know.
            _ => {
                crate::errno::set(libc::EINVAL);
                return -1;
            }
        };
        (CStr::from_ptr(operation), subject)
    };
    let allowed = match (filter & FILTER_TYPE, subject) {
        (FILTER_PATH, Some(path)) => {
            let path = prefix::ns::to_host(path);
            host::allows(pid, operation, Some((Subject::Path, &path)))
        }
        (FILTER_LOCAL_NAME, Some(name)) => {
            host::allows(pid, operation, Some((Subject::LocalName, name)))
        }
        (_, Some(name)) => host::allows(pid, operation, Some((Subject::GlobalName, name))),
        (_, None) => host::allows(pid, operation, None),
    };
    c_int::from(!allowed)
}

/// [`sandbox_check`] for a native guest, whose optional argument is on the
/// stack, where this host's own C-variadic functions look for it.
///
/// # Safety
///
/// As [`sandbox_check`].
#[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
pub unsafe extern "C" fn native_sandbox_check(
    pid: libc::pid_t,
    operation: *const c_char,
    filter: c_int,
    mut args: ...
) -> c_int {
    let subject = match filter & FILTER_TYPE {
        FILTER_NONE => std::ptr::null(),
        // SAFETY: the caller passes one for every other type.
        _ => unsafe { args.next_arg::<*const c_char>() },
    };
    // SAFETY: the caller's obligations, unchanged.
    unsafe { sandbox_check(pid, operation, filter, subject) }
}

crate::stack_args! {
    pub darwin_sandbox_check = sandbox_check, 3, 1;
}

/// Whether this process's sandbox lets it start the program at the host path
/// `path`, by `operation`; the errno when it does not. A program that is not
/// there is for whoever goes on to start it to find missing.
pub fn may_execute(operation: &CStr, path: &CStr) -> Result<(), c_int> {
    let pid = crate::process::host_self();
    let denied = || !host::allows(pid, operation, Some((Subject::Path, path)));
    // SAFETY: a NUL-terminated path.
    let found = || unsafe { libc::access(path.as_ptr(), libc::F_OK) } == 0;
    match host::confined(pid) && denied() && found() {
        true => Err(libc::EPERM),
        false => Ok(()),
    }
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
/// With [`UNSAFE_VAR`] set, the "bytecode" is the source itself, which only
/// this module's [`sandbox_apply`] reads.
///
/// # Safety
///
/// `source` is a NUL-terminated string, `params` null or from
/// [`sandbox_create_params`], and `errorbuf` null or writable.
pub unsafe extern "C" fn sandbox_compile_string(
    source: *const c_char,
    params: *mut Parameters,
    errorbuf: *mut *mut c_char,
) -> *mut Profile {
    // SAFETY: the caller's string.
    let source = unsafe { CStr::from_ptr(source) };
    // SAFETY: the caller's obligations, unchanged.
    unsafe { compile("sandbox_compile_string", source, params, errorbuf) }
}

/// # Safety
///
/// As [`sandbox_compile_string`].
unsafe fn compile(
    entry: &str,
    source: &CStr,
    params: *mut Parameters,
    errorbuf: *mut *mut c_char,
) -> *mut Profile {
    // SAFETY: null or live parameters, by contract.
    let parameters = unsafe { params.as_ref() }.map_or(&[][..], Vec::as_slice);
    let compiled = match *UNENFORCED {
        true => Ok(host::Profile {
            builtin: None,
            bytecode: source.to_bytes().to_vec(),
        }),
        false => translate(entry, source, parameters),
    };
    match compiled {
        Ok(profile) => {
            let data = Box::leak(profile.bytecode.into_boxed_slice());
            Box::into_raw(Box::new(Profile {
                builtin: profile
                    .builtin
                    .map_or(std::ptr::null_mut(), CString::into_raw),
                size: data.len(),
                data: data.as_mut_ptr(),
            }))
        }
        Err(message) => {
            // SAFETY: the caller's out-parameter.
            unsafe { report(&message, errorbuf) };
            std::ptr::null_mut()
        }
    }
}

/// `sandbox_profile_t sandbox_compile_file(const char *path, sandbox_params_t,
/// char **error)`
///
/// # Safety
///
/// As [`sandbox_compile_string`], for `path`.
pub unsafe extern "C" fn sandbox_compile_file(
    path: *const c_char,
    params: *mut Parameters,
    errorbuf: *mut *mut c_char,
) -> *mut Profile {
    // SAFETY: the caller's string.
    let path = unsafe { CStr::from_ptr(path) }.to_string_lossy();
    let read = std::fs::read(file(&path))
        .map_err(|error| error.to_string())
        .and_then(|text| CString::new(text).map_err(|_| "is not text".to_string()));
    match read {
        // SAFETY: the caller's obligations, unchanged.
        Ok(source) => unsafe { compile("sandbox_compile_file", &source, params, errorbuf) },
        Err(why) => {
            // SAFETY: the caller's out-parameter.
            unsafe { report(format!("{path}: {why}").as_bytes(), errorbuf) };
            std::ptr::null_mut()
        }
    }
}

/// `void sandbox_free_profile(sandbox_profile_t)`
///
/// # Safety
///
/// `profile` is null or from [`sandbox_compile_string`], and given up here.
pub unsafe extern "C" fn sandbox_free_profile(profile: *mut Profile) {
    if profile.is_null() {
        return;
    }
    // SAFETY: the caller's obligation; `compile` made each part.
    unsafe {
        let profile = Box::from_raw(profile);
        if !profile.builtin.is_null() {
            drop(CString::from_raw(profile.builtin));
        }
        let data = std::ptr::slice_from_raw_parts_mut(profile.data, profile.size);
        drop(Box::from_raw(data));
    }
}

/// `int sandbox_apply(sandbox_profile_t)`
///
/// # Safety
///
/// `profile` is as [`sandbox_compile_string`] made one, wherever its parts are.
pub unsafe extern "C" fn sandbox_apply(profile: *const Profile) -> c_int {
    if *UNENFORCED {
        pretend("sandbox_apply");
        return 0;
    }
    // SAFETY: the caller's profile, whose parts are live and copied here.
    let profile = unsafe {
        let Profile {
            builtin,
            data,
            size,
        } = *profile;
        host::Profile {
            builtin: (!builtin.is_null()).then(|| CStr::from_ptr(builtin).to_owned()),
            bytecode: match data.is_null() {
                true => Vec::new(),
                false => std::slice::from_raw_parts(data, size).to_vec(),
            },
        }
    };
    match enforce(&profile) {
        Ok(()) => 0,
        Err(error) => {
            crate::errno::set(error.errno().unwrap_or(libc::EINVAL));
            -1
        }
    }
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

/// `errno` for an extension call the host refused.
fn refused(error: std::io::Error) {
    crate::errno::set(error.errno().unwrap_or(libc::ENOTSUP));
}

/// `char *sandbox_extension_issue_file(const char *class, const char *path,
/// uint32_t flags)`
///
/// # Safety
///
/// Both strings are NUL-terminated.
pub unsafe extern "C" fn sandbox_extension_issue_file(
    class: *const c_char,
    path: *const c_char,
    flags: u32,
) -> *mut c_char {
    // SAFETY: the caller's strings.
    let (class, path) = unsafe { (CStr::from_ptr(class), CStr::from_ptr(path)) };
    match host::issue_file(class, &prefix::ns::to_host(path), flags) {
        // SAFETY: a C string; the copy is the guest's to `free`.
        Ok(token) => unsafe { libc::strdup(token.as_ptr()) },
        Err(error) => {
            refused(error);
            std::ptr::null_mut()
        }
    }
}

/// `int64_t sandbox_extension_consume(const char *token)`
///
/// # Safety
///
/// `token` is a NUL-terminated string.
pub unsafe extern "C" fn sandbox_extension_consume(token: *const c_char) -> i64 {
    // SAFETY: the caller's string.
    let token = unsafe { CStr::from_ptr(token) };
    host::consume(token).unwrap_or_else(|error| {
        refused(error);
        -1
    })
}

/// `int sandbox_extension_release(int64_t handle)`
pub extern "C" fn sandbox_extension_release(handle: i64) -> c_int {
    match host::release(handle) {
        Ok(()) => 0,
        Err(error) => {
            refused(error);
            -1
        }
    }
}

exports::exports! {
    functions in crate::library::SYSTEM_SANDBOX {
        "sandbox_init" => sandbox_init,
        "sandbox_init_with_parameters" => sandbox_init_with_parameters,
        "sandbox_free_error" => sandbox_free_error,
        "sandbox_check" => darwin_sandbox_check,
        "sandbox_extension_issue_file" => sandbox_extension_issue_file,
        "sandbox_extension_consume" => sandbox_extension_consume,
        "sandbox_extension_release" => sandbox_extension_release,
    }
    functions in crate::library::SANDBOX {
        "sandbox_create_params" => sandbox_create_params,
        "sandbox_set_param" => sandbox_set_param,
        "sandbox_free_params" => sandbox_free_params,
        "sandbox_compile_string" => sandbox_compile_string,
        "sandbox_compile_file" => sandbox_compile_file,
        "sandbox_free_profile" => sandbox_free_profile,
        "sandbox_apply" => sandbox_apply,
    }
    data {
        "_APP_SANDBOX_READ" => &raw const READ as usize as u64,
        "_APP_SANDBOX_READ_WRITE" => &raw const READ_WRITE as usize as u64,
    }
}
