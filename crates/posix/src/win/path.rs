//! Host paths, which this workspace holds as UTF-8 and Win32 takes as UTF-16.

use std::ffi::{CStr, OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW};

use super::errno::{Res, last};
use super::*;

/// Win32's own limit for a path without the `\\?\` prefix.
const MAX_PATH: usize = 260;
const VERBATIM: &str = r"\\?\";
const VERBATIM_UNC: &str = r"\\?\UNC\";

/// The path a C string names.
///
/// # Safety
/// `path` must be null or NUL-terminated.
pub(crate) unsafe fn from_c(path: *const c_char) -> Res<PathBuf> {
    if path.is_null() {
        return Err(EFAULT);
    }
    // SAFETY: the caller's promise.
    let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
    if bytes.is_empty() {
        return Err(ENOENT);
    }
    let text = str::from_utf8(bytes).map_err(|_| EILSEQ)?;
    Ok(PathBuf::from(to_win32(text)))
}

/// What Win32 will not have in a name, besides the separators.
const RESERVED: &str = ":*?\"<>|";
/// Where the characters of a name that Win32 will not have go: into Unicode's
/// private use, at their own value past this, as Cygwin and WSL put them.
const PRIVATE: u32 = 0xf000;

/// `path` with the separators and names Win32 takes.
pub(crate) fn to_win32(path: &str) -> String {
    // A verbatim path takes no `/`, and any other takes either.
    let path = path.replace('/', r"\");
    let (start, names) = match path.as_bytes() {
        _ if path.starts_with(r"\\") => return path,
        [letter, b':'] | [letter, b':', b'\\', ..] if letter.is_ascii_alphabetic() => {
            path.split_at(2)
        }
        _ => ("", path.as_str()),
    };
    let private = |c: char| char::from_u32(PRIVATE + c as u32).unwrap_or(c);
    let mut out = start.to_string();
    for (n, name) in names.split('\\').enumerate() {
        if n != 0 {
            out.push('\\');
        }
        // Win32 drops these from a name's end, other than those of `.` and `..`.
        let kept = match name {
            "." | ".." => name.len(),
            _ => name.trim_end_matches(['.', ' ']).len(),
        };
        out.extend(name.char_indices().map(|(at, c)| {
            match at >= kept || c.is_ascii_control() || RESERVED.contains(c) {
                true => private(c),
                false => c,
            }
        }));
    }
    out
}

/// `path` with the characters [`to_win32`] moved put back.
pub(crate) fn from_win32(path: &str) -> String {
    path.chars()
        .map(|c| {
            (c as u32)
                .checked_sub(PRIVATE)
                .and_then(char::from_u32)
                .filter(|c| c.is_ascii_control() || matches!(c, '.' | ' ') || RESERVED.contains(*c))
                .unwrap_or(c)
        })
        .collect()
}

/// `path` without `\\?\`, which [`wide`] puts back where it is needed.
fn plain(path: &OsStr) -> String {
    let text = path.to_string_lossy();
    match text.strip_prefix(VERBATIM_UNC) {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(VERBATIM).unwrap_or(&text).to_string(),
    }
}

/// `path` as this workspace spells one: without `\\?\`, and with `/`.
pub(crate) fn to_posix(path: &OsStr) -> String {
    from_win32(&plain(path)).replace('\\', "/")
}

/// NUL-terminated UTF-16 for a Win32 call, verbatim where it is too long to be
/// anything else.
pub(crate) fn wide(path: &Path) -> Vec<u16> {
    let plain = |path: &OsStr| path.encode_wide().chain([0]).collect::<Vec<u16>>();
    let encoded = plain(path.as_os_str());
    if encoded.len() < MAX_PATH - 12 || path.to_string_lossy().starts_with(VERBATIM) {
        return encoded;
    }
    match std::path::absolute(path) {
        Ok(absolute) => plain(OsStr::new(&format!("{VERBATIM}{}", absolute.display()))),
        Err(_) => encoded,
    }
}

/// UTF-16 from Win32, up to its NUL if it has one.
pub(crate) fn from_wide(text: &[u16]) -> OsString {
    let len = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    OsString::from_wide(&text[..len])
}

/// Where the file `handle` has open is now, as Win32 spells it.
pub(crate) fn of_handle(handle: HANDLE) -> Res<PathBuf> {
    let mut buffer = vec![0u16; MAX_PATH];
    loop {
        // SAFETY: a buffer with its length.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                handle,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                FILE_NAME_NORMALIZED,
            )
        } as usize;
        match len {
            0 => return Err(last()),
            len if len < buffer.len() => {
                return Ok(PathBuf::from(plain(&from_wide(&buffer[..len]))));
            }
            len => buffer.resize(len + 1, 0),
        }
    }
}

/// `path` against directory descriptor `dirfd`, as the `*at` calls take it.
pub(crate) fn at(dirfd: c_int, path: PathBuf) -> Res<PathBuf> {
    if dirfd == AT_FDCWD || path.is_absolute() || path.has_root() {
        return Ok(path);
    }
    let directory = super::fd::get(dirfd)?;
    let handle = directory.object.handle().ok_or(ENOTDIR)?;
    Ok(of_handle(handle)?.join(path))
}

/// Copies `text` and a NUL into a caller's buffer.
///
/// # Safety
/// `out` must be `size` writable bytes.
pub(crate) unsafe fn copy_out(text: &[u8], out: *mut c_char, size: usize) -> Res<()> {
    if out.is_null() {
        return Err(EINVAL);
    }
    if text.len() >= size {
        return Err(ERANGE);
    }
    // SAFETY: the caller's promise, checked against `size`.
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr().cast(), out, text.len());
        *out.add(text.len()) = 0;
    }
    Ok(())
}

/// `text` as a C string from `malloc`, for a caller that will `free` it.
pub(crate) fn duplicate(text: &[u8]) -> *mut c_char {
    // SAFETY: an allocation one byte longer than the text.
    unsafe {
        let out = malloc(text.len() + 1).cast::<c_char>();
        if !out.is_null() {
            std::ptr::copy_nonoverlapping(text.as_ptr().cast(), out, text.len());
            *out.add(text.len()) = 0;
        }
        out
    }
}
