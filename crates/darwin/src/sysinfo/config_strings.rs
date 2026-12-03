use std::ffi::{CStr, CString, c_char};

#[cfg(not(target_os = "macos"))]
use crate::malloc::{free, malloc};
#[cfg(target_os = "macos")]
use libc::{free, malloc};

const CS_PATH: i32 = 1;
const CS_POSIX_V6_ILP32_OFF32_CFLAGS: i32 = 2;
const CS_POSIX_V6_ILP32_OFF32_LDFLAGS: i32 = 3;
const CS_POSIX_V6_ILP32_OFF32_LIBS: i32 = 4;
const CS_POSIX_V6_ILP32_OFFBIG_CFLAGS: i32 = 5;
const CS_POSIX_V6_ILP32_OFFBIG_LDFLAGS: i32 = 6;
const CS_POSIX_V6_ILP32_OFFBIG_LIBS: i32 = 7;
const CS_POSIX_V6_LP64_OFF64_CFLAGS: i32 = 8;
const CS_POSIX_V6_LP64_OFF64_LDFLAGS: i32 = 9;
const CS_POSIX_V6_LP64_OFF64_LIBS: i32 = 10;
const CS_POSIX_V6_LPBIG_OFFBIG_CFLAGS: i32 = 11;
const CS_POSIX_V6_LPBIG_OFFBIG_LDFLAGS: i32 = 12;
const CS_POSIX_V6_LPBIG_OFFBIG_LIBS: i32 = 13;
const CS_POSIX_V6_WIDTH_RESTRICTED_ENVS: i32 = 14;
const CS_XBS5_ILP32_OFF32_CFLAGS: i32 = 20;
const CS_XBS5_ILP32_OFF32_LDFLAGS: i32 = 21;
const CS_XBS5_ILP32_OFF32_LIBS: i32 = 22;
const CS_XBS5_ILP32_OFF32_LINTFLAGS: i32 = 23;
const CS_XBS5_ILP32_OFFBIG_CFLAGS: i32 = 24;
const CS_XBS5_ILP32_OFFBIG_LDFLAGS: i32 = 25;
const CS_XBS5_ILP32_OFFBIG_LIBS: i32 = 26;
const CS_XBS5_ILP32_OFFBIG_LINTFLAGS: i32 = 27;
const CS_XBS5_LP64_OFF64_CFLAGS: i32 = 28;
const CS_XBS5_LP64_OFF64_LDFLAGS: i32 = 29;
const CS_XBS5_LP64_OFF64_LIBS: i32 = 30;
const CS_XBS5_LP64_OFF64_LINTFLAGS: i32 = 31;
const CS_XBS5_LPBIG_OFFBIG_CFLAGS: i32 = 32;
const CS_XBS5_LPBIG_OFFBIG_LDFLAGS: i32 = 33;
const CS_XBS5_LPBIG_OFFBIG_LIBS: i32 = 34;
const CS_XBS5_LPBIG_OFFBIG_LINTFLAGS: i32 = 35;
const CS_DARWIN_USER_DIR: i32 = 65536;
const CS_DARWIN_USER_TEMP_DIR: i32 = 65537;
const CS_DARWIN_USER_CACHE_DIR: i32 = 65538;

unsafe fn copy(value: &CStr, out: *mut c_char, len: usize) -> usize {
    let bytes = value.to_bytes();
    if !out.is_null() && len != 0 {
        let n = bytes.len().min(len - 1);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.cast(), n);
            out.add(n).write(0);
        }
    }
    bytes.len() + 1
}

unsafe fn standard_path(out: *mut c_char, len: usize) -> usize {
    let mib = [crate::sysctl::CTL_USER, crate::sysctl::USER_CS_PATH];
    let mut size = 0;
    let query = |value, size: &mut usize| unsafe {
        crate::sysctl::sysctl(
            mib.as_ptr(),
            mib.len() as u32,
            value,
            size,
            std::ptr::null_mut(),
            0,
        )
    };
    if query(std::ptr::null_mut(), &mut size) != 0 {
        return 0;
    }
    if out.is_null() || len == 0 {
        return size;
    }
    let buffer = unsafe { malloc(size) };
    if buffer.is_null() {
        return 0;
    }
    if query(buffer, &mut size) != 0 {
        let error = crate::errno::get();
        unsafe { free(buffer) };
        crate::errno::set(error);
        return 0;
    }
    let bytes = unsafe { CStr::from_ptr(buffer.cast()).to_bytes() };
    let copied = bytes.len().min(len - 1);
    // CS_PATH uses strncpy's zero padding, unlike the other selectors.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.cast(), copied);
        std::ptr::write_bytes(out.add(copied), 0, len - copied);
        free(buffer);
    }
    size
}

fn temporary_fallback(original_error: i32) -> Result<CString, i32> {
    let temp = unsafe { crate::env::getenv(c"TMPDIR".as_ptr()) };
    if !temp.is_null() && unsafe { crate::stat::access(temp, libc::W_OK) } == 0 {
        return Ok(unsafe { CStr::from_ptr(temp).to_owned() });
    }
    if unsafe { crate::stat::access(c"/var/tmp/".as_ptr(), libc::W_OK) } == 0 {
        return Ok(c"/var/tmp/".to_owned());
    }
    Err(if original_error == libc::ENOMEM {
        libc::ENOMEM
    } else {
        libc::EIO
    })
}

pub(super) unsafe extern "C" fn confstr(name: i32, out: *mut c_char, len: usize) -> usize {
    let value = match name {
        CS_PATH => return unsafe { standard_path(out, len) },
        CS_POSIX_V6_ILP32_OFF32_CFLAGS
        | CS_POSIX_V6_ILP32_OFF32_LDFLAGS
        | CS_POSIX_V6_ILP32_OFF32_LIBS
        | CS_POSIX_V6_ILP32_OFFBIG_LIBS
        | CS_POSIX_V6_LP64_OFF64_LIBS
        | CS_POSIX_V6_LPBIG_OFFBIG_LIBS
        | CS_XBS5_ILP32_OFF32_CFLAGS
        | CS_XBS5_ILP32_OFF32_LDFLAGS
        | CS_XBS5_ILP32_OFF32_LIBS
        | CS_XBS5_ILP32_OFF32_LINTFLAGS
        | CS_XBS5_ILP32_OFFBIG_LIBS
        | CS_XBS5_ILP32_OFFBIG_LINTFLAGS
        | CS_XBS5_LP64_OFF64_LIBS
        | CS_XBS5_LP64_OFF64_LINTFLAGS
        | CS_XBS5_LPBIG_OFFBIG_LIBS
        | CS_XBS5_LPBIG_OFFBIG_LINTFLAGS => c"",
        CS_POSIX_V6_ILP32_OFFBIG_CFLAGS
        | CS_POSIX_V6_ILP32_OFFBIG_LDFLAGS
        | CS_XBS5_ILP32_OFFBIG_CFLAGS
        | CS_XBS5_ILP32_OFFBIG_LDFLAGS => c"-W 32",
        CS_POSIX_V6_LP64_OFF64_CFLAGS
        | CS_POSIX_V6_LP64_OFF64_LDFLAGS
        | CS_POSIX_V6_LPBIG_OFFBIG_CFLAGS
        | CS_POSIX_V6_LPBIG_OFFBIG_LDFLAGS
        | CS_XBS5_LP64_OFF64_CFLAGS
        | CS_XBS5_LP64_OFF64_LDFLAGS
        | CS_XBS5_LPBIG_OFFBIG_CFLAGS
        | CS_XBS5_LPBIG_OFFBIG_LDFLAGS => c"-W 64",
        CS_POSIX_V6_WIDTH_RESTRICTED_ENVS => c"_POSIX_V6_LP64_OFF64",
        CS_DARWIN_USER_DIR..=CS_DARWIN_USER_CACHE_DIR => {
            let directory = super::userdirs::directory((name - CS_DARWIN_USER_DIR) as u32);
            let value = match directory {
                Ok(value) => value,
                Err(error) => {
                    crate::errno::set(error);
                    let fallback = if name == CS_DARWIN_USER_TEMP_DIR {
                        temporary_fallback(error)
                    } else {
                        Err(if error == libc::ENOMEM {
                            libc::ENOMEM
                        } else {
                            libc::EIO
                        })
                    };
                    match fallback {
                        Ok(value) => value,
                        Err(error) => {
                            crate::errno::set(error);
                            return 0;
                        }
                    }
                }
            };
            return unsafe { copy(&value, out, len) };
        }
        _ => {
            crate::errno::set(libc::EINVAL);
            return 0;
        }
    };
    unsafe { copy(value, out, len) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_strings_report_size_without_overwriting_the_tail() {
        let mut out = [0x55u8; 32];
        assert_eq!(unsafe { confstr(8, out.as_mut_ptr().cast(), out.len()) }, 6);
        assert_eq!(&out[..6], b"-W 64\0");
        assert!(out[6..].iter().all(|byte| *byte == 0x55));
        assert_eq!(unsafe { confstr(8, out.as_mut_ptr().cast(), 2) }, 6);
        assert_eq!(&out[..2], b"-\0");
        assert_eq!(unsafe { confstr(14, std::ptr::null_mut(), 100) }, 21);
    }

    #[test]
    fn standard_path_zero_pads_and_unsupported_names_leave_the_buffer_alone() {
        let mut out = [0x55u8; 64];
        let n = unsafe { confstr(CS_PATH, out.as_mut_ptr().cast(), out.len()) };
        assert_eq!(&out[..n], b"/usr/bin:/bin:/usr/sbin:/sbin\0");
        assert!(out[n..].iter().all(|byte| *byte == 0));
        let before = out;
        assert_eq!(
            unsafe { confstr(-1, out.as_mut_ptr().cast(), out.len()) },
            0
        );
        assert_eq!(crate::errno::get(), libc::EINVAL);
        assert_eq!(out, before);
    }
}
