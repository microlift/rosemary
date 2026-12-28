//! Users and groups: there is the one this process runs as.

use std::ffi::{CStr, CString};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, PSID, TOKEN_PRIMARY_GROUP,
    TOKEN_QUERY, TOKEN_USER, TokenPrimaryGroup, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::System::WindowsProgramming::GetUserNameW;

use super::*;

/// The last part of a security identifier, which numbers its user or group.
///
/// # Safety
/// `sid` must be a valid identifier.
unsafe fn number(sid: PSID) -> u32 {
    // SAFETY: the caller's promise; every identifier here has at least one part.
    unsafe { *GetSidSubAuthority(sid, u32::from(*GetSidSubAuthorityCount(sid)) - 1) }
}

/// What `process`'s token says of `class`, in an aligned buffer.
fn token(process: HANDLE, class: i32) -> Option<Vec<u64>> {
    let mut token: HANDLE = std::ptr::null_mut();
    let mut buffer = vec![0u64; 64];
    let mut len = 0;
    // SAFETY: a writable handle, and a buffer with its size.
    unsafe {
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let size = size_of_val(&buffer[..]) as u32;
        let ok = GetTokenInformation(token, class, buffer.as_mut_ptr().cast(), size, &mut len);
        CloseHandle(token);
        (ok != 0).then_some(buffer)
    }
}

struct Account {
    uid: uid_t,
    gid: gid_t,
    name: CString,
    home: CString,
}

/// The user and group `process` runs as.
///
/// # Safety
/// `process` must be a handle that allows its information to be asked for.
pub unsafe fn owner_of(process: HANDLE) -> Option<(uid_t, gid_t)> {
    let user = token(process, TokenUser)?;
    let group = token(process, TokenPrimaryGroup)?;
    // SAFETY: the structure each class is answered with, whose identifier is in the
    // same buffer.
    unsafe {
        Some((
            number((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid),
            number((*group.as_ptr().cast::<TOKEN_PRIMARY_GROUP>()).PrimaryGroup),
        ))
    }
}

/// What stands in when Windows will not say.
const UNKNOWN: u32 = 1000;

fn account() -> &'static Account {
    static ACCOUNT: OnceLock<Account> = OnceLock::new();
    ACCOUNT.get_or_init(|| {
        // SAFETY: a handle that is always valid.
        let (uid, gid) = unsafe { owner_of(GetCurrentProcess()) }.unwrap_or((UNKNOWN, UNKNOWN));
        let mut name = [0u16; 257];
        let mut len = name.len() as u32;
        // SAFETY: a buffer with its size.
        let known = unsafe { GetUserNameW(name.as_mut_ptr(), &mut len) } != 0;
        let name = match known {
            true => super::path::from_wide(&name).to_string_lossy().into_owned(),
            false => "user".into(),
        };
        let home = std::env::var_os("USERPROFILE")
            .map_or_else(|| "/".into(), |home| super::path::to_posix(&home));
        Account {
            uid,
            gid,
            name: CString::new(name).unwrap_or_default(),
            home: CString::new(home).unwrap_or_default(),
        }
    })
}

pub unsafe extern "C" fn getuid() -> uid_t {
    account().uid
}

pub unsafe extern "C" fn geteuid() -> uid_t {
    account().uid
}

pub unsafe extern "C" fn getgid() -> gid_t {
    account().gid
}

pub unsafe extern "C" fn getegid() -> gid_t {
    account().gid
}

fn user() -> passwd {
    let account = account();
    let text = |text: &'static CStr| text.as_ptr().cast_mut();
    passwd {
        pw_name: text(&account.name),
        pw_passwd: text(c"x"),
        pw_uid: account.uid,
        pw_gid: account.gid,
        pw_gecos: text(&account.name),
        pw_dir: text(&account.home),
        pw_shell: text(c"/bin/sh"),
    }
}

fn own_group() -> group {
    /// A group's members, of which none are listed.
    struct Members([*mut c_char; 1]);
    // SAFETY: a null that nothing writes.
    unsafe impl Sync for Members {}
    static NONE: Members = Members([std::ptr::null_mut()]);
    let account = account();
    group {
        gr_name: account.name.as_ptr().cast_mut(),
        gr_passwd: c"x".as_ptr().cast_mut(),
        gr_gid: account.gid,
        gr_mem: NONE.0.as_ptr().cast_mut(),
    }
}

/// Every string in these is static, so the caller's buffer goes unused.
unsafe fn give<T>(found: Option<T>, out: *mut T, result: *mut *mut T) -> c_int {
    // SAFETY: the caller's objects.
    unsafe {
        *result = match found {
            Some(found) => {
                out.write(found);
                out
            }
            None => std::ptr::null_mut(),
        };
    }
    0
}

unsafe fn is_own_name(name: *const c_char) -> bool {
    // SAFETY: the caller's NUL-terminated name.
    unsafe { CStr::from_ptr(name) }
        .to_bytes()
        .eq_ignore_ascii_case(account().name.as_bytes())
}

pub unsafe extern "C" fn getpwuid_r(
    uid: uid_t,
    out: *mut passwd,
    _: *mut c_char,
    _: size_t,
    result: *mut *mut passwd,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe { give((uid == getuid()).then(user), out, result) }
}

pub unsafe extern "C" fn getpwnam_r(
    name: *const c_char,
    out: *mut passwd,
    _: *mut c_char,
    _: size_t,
    result: *mut *mut passwd,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe { give(is_own_name(name).then(user), out, result) }
}

pub unsafe extern "C" fn getgrgid_r(
    gid: gid_t,
    out: *mut group,
    _: *mut c_char,
    _: size_t,
    result: *mut *mut group,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe { give((gid == getgid()).then(own_group), out, result) }
}

pub unsafe extern "C" fn getgrnam_r(
    name: *const c_char,
    out: *mut group,
    _: *mut c_char,
    _: size_t,
    result: *mut *mut group,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe { give(is_own_name(name).then(own_group), out, result) }
}

/// An answer that stays put, since it never changes.
macro_rules! kept {
    ($make:expr, $type:ty) => {{
        struct Kept($type);
        // SAFETY: pointers to static text, which nothing writes.
        unsafe impl Send for Kept {}
        unsafe impl Sync for Kept {}
        static KEPT: OnceLock<Kept> = OnceLock::new();
        (&raw const KEPT.get_or_init(|| Kept($make)).0).cast_mut()
    }};
}

pub unsafe extern "C" fn getpwuid(uid: uid_t) -> *mut passwd {
    match uid == unsafe { getuid() } {
        true => kept!(user(), passwd),
        false => std::ptr::null_mut(),
    }
}

pub unsafe extern "C" fn getpwnam(name: *const c_char) -> *mut passwd {
    // SAFETY: the caller's name.
    match unsafe { is_own_name(name) } {
        true => unsafe { getpwuid(getuid()) },
        false => std::ptr::null_mut(),
    }
}

pub unsafe extern "C" fn getgrgid(gid: gid_t) -> *mut group {
    match gid == unsafe { getgid() } {
        true => kept!(own_group(), group),
        false => std::ptr::null_mut(),
    }
}

pub unsafe extern "C" fn getgrnam(name: *const c_char) -> *mut group {
    // SAFETY: the caller's name.
    match unsafe { is_own_name(name) } {
        true => unsafe { getgrgid(getgid()) },
        false => std::ptr::null_mut(),
    }
}

pub unsafe extern "C" fn getgrouplist(
    _: *const c_char,
    group: gid_t,
    out: *mut gid_t,
    count: *mut c_int,
) -> c_int {
    // SAFETY: the caller's array and its length.
    unsafe {
        let room = std::mem::replace(&mut *count, 1);
        if room < 1 {
            return -1;
        }
        *out = group;
    }
    1
}

pub unsafe extern "C" fn getgroups(count: c_int, out: *mut gid_t) -> c_int {
    if count > 0 {
        // SAFETY: the caller's array, with room for one.
        unsafe { *out = getgid() };
    }
    1
}

/// A list of one: what `next` answers, once after each rewinding.
struct Once(std::sync::atomic::AtomicBool);

impl Once {
    const fn new() -> Once {
        Once(std::sync::atomic::AtomicBool::new(false))
    }

    fn rewind(&self) {
        self.0.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    fn next<T>(&self, item: impl FnOnce() -> *mut T) -> *mut T {
        match self.0.swap(true, std::sync::atomic::Ordering::Relaxed) {
            true => std::ptr::null_mut(),
            false => item(),
        }
    }
}

static USERS: Once = Once::new();
static GROUPS: Once = Once::new();
static SHELLS: Once = Once::new();

pub unsafe extern "C" fn setpwent() {
    USERS.rewind();
}

pub unsafe extern "C" fn endpwent() {
    USERS.rewind();
}

pub unsafe extern "C" fn getpwent() -> *mut passwd {
    // SAFETY: neither asks anything of its caller.
    USERS.next(|| unsafe { getpwuid(getuid()) })
}

pub unsafe extern "C" fn setgrent() {
    GROUPS.rewind();
}

pub unsafe extern "C" fn endgrent() {
    GROUPS.rewind();
}

pub unsafe extern "C" fn getgrent() -> *mut group {
    // SAFETY: neither asks anything of its caller.
    GROUPS.next(|| unsafe { getgrgid(getgid()) })
}

pub unsafe extern "C" fn setusershell() {
    SHELLS.rewind();
}

pub unsafe extern "C" fn endusershell() {
    SHELLS.rewind();
}

pub unsafe extern "C" fn getusershell() -> *mut c_char {
    SHELLS.next(|| c"/bin/sh".as_ptr().cast_mut())
}

pub unsafe extern "C" fn getlogin() -> *mut c_char {
    account().name.as_ptr().cast_mut()
}

pub unsafe extern "C" fn getlogin_r(out: *mut c_char, size: size_t) -> c_int {
    // SAFETY: the caller's buffer.
    match unsafe { super::path::copy_out(account().name.as_bytes(), out, size) } {
        Ok(()) => 0,
        Err(errno) => errno,
    }
}
