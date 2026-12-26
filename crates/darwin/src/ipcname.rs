//! Names and keys of the host kernel's IPC objects.
//!
//! They live in one namespace for the whole machine, so a guest's would reach
//! the objects of the same program running outside the prefix. Each prefix has
//! its own spelling of them; without a prefix they are the guest's own.

use std::ffi::{CStr, CString, c_char, c_int};
use std::sync::LazyLock;

use sha2::{Digest, Sha256};

/// `PSHMNAMLEN`, the longest shared memory name the kernel takes.
pub const SHARED_MEMORY_NAME_MAX: usize = 31;
/// `PSEMNAMLEN` less the terminator, the longest semaphore name it takes.
pub const SEMAPHORE_NAME_MAX: usize = 30;

const HOST_PREFIX: &str = "/rosemary.";
const HOST_DIGITS: usize = SEMAPHORE_NAME_MAX - HOST_PREFIX.len();

/// What tells this prefix from every other: its directory's identity, which
/// two spellings of its path share.
static NAMESPACE: LazyLock<Option<Vec<u8>>> = LazyLock::new(|| {
    use libc::os::fs::MetadataExt;
    let directory = prefix::ns::current()?.directory();
    Some(match std::fs::metadata(directory) {
        Ok(meta) => [meta.dev().to_ne_bytes(), meta.ino().to_ne_bytes()].concat(),
        Err(_) => directory.as_os_str().as_encoded_bytes().to_vec(),
    })
});

fn digest(namespace: &[u8], kind: &[u8], name: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in [namespace, kind, name] {
        hash.update((part.len() as u64).to_ne_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}

fn name_in(namespace: &[u8], name: &CStr, longest: usize) -> CString {
    let bytes = name.to_bytes();
    // The kernel refuses these, and its answer is the guest's.
    if bytes.is_empty() || bytes.len() > longest {
        return name.to_owned();
    }
    let digits: String = digest(namespace, b"name", bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    CString::new(format!("{HOST_PREFIX}{}", &digits[..HOST_DIGITS])).expect("no NUL in hex digits")
}

fn key_in(namespace: &[u8], key: libc::key_t) -> libc::key_t {
    if key == libc::IPC_PRIVATE {
        return key;
    }
    let digest = digest(namespace, b"key", &key.to_ne_bytes());
    match libc::key_t::from_ne_bytes([digest[0], digest[1], digest[2], digest[3]]) {
        libc::IPC_PRIVATE => 1,
        host => host,
    }
}

/// The host's name for the guest's `name`, which a call takes up to `longest`
/// bytes of. `None` is a null pointer.
///
/// # Safety
///
/// `name` is null or a NUL-terminated string.
pub unsafe fn host_name(name: *const c_char, longest: usize) -> Option<CString> {
    if name.is_null() {
        return None;
    }
    // SAFETY: non-null, and NUL-terminated by contract.
    let name = unsafe { CStr::from_ptr(name) };
    Some(match NAMESPACE.as_deref() {
        Some(namespace) => name_in(namespace, name, longest),
        None => name.to_owned(),
    })
}

/// The pointer a host call is given for [`host_name`]'s answer.
pub fn pointer(name: &Option<CString>) -> *const c_char {
    name.as_ref().map_or(std::ptr::null(), |name| name.as_ptr())
}

/// The host's key for the guest's.
///
/// FIXME (ACCURACY): `IPC_STAT` reports the host's key, not the guest's.
fn host_key(key: libc::key_t) -> libc::key_t {
    match NAMESPACE.as_deref() {
        Some(namespace) => key_in(namespace, key),
        None => key,
    }
}

/// `int shm_unlink(const char *)`
///
/// # Safety
///
/// `name` is a NUL-terminated string.
pub unsafe extern "C" fn shm_unlink(name: *const c_char) -> c_int {
    let name = unsafe { host_name(name, SHARED_MEMORY_NAME_MAX) };
    unsafe { libc::shm_unlink(pointer(&name)) }
}

/// `int sem_unlink(const char *)`
///
/// # Safety
///
/// `name` is a NUL-terminated string.
pub unsafe extern "C" fn sem_unlink(name: *const c_char) -> c_int {
    let name = unsafe { host_name(name, SEMAPHORE_NAME_MAX) };
    unsafe { libc::sem_unlink(pointer(&name)) }
}

/// `int semget(key_t, int, int)`
pub extern "C" fn semget(key: libc::key_t, count: c_int, flags: c_int) -> c_int {
    // SAFETY: no pointers.
    unsafe { libc::semget(host_key(key), count, flags) }
}

/// `int shmget(key_t, size_t, int)`
pub extern "C" fn shmget(key: libc::key_t, size: usize, flags: c_int) -> c_int {
    // SAFETY: no pointers.
    unsafe { libc::shmget(host_key(key), size, flags) }
}

/// `int msgget(key_t, int)`
pub extern "C" fn msgget(key: libc::key_t, flags: c_int) -> c_int {
    unsafe extern "C" {
        fn msgget(key: libc::key_t, flags: c_int) -> c_int;
    }
    // SAFETY: no pointers.
    unsafe { msgget(host_key(key), flags) }
}

exports::exports! {
    functions in crate::library::SYSTEM_KERNEL {
        "shm_unlink" => shm_unlink,
        "sem_unlink" => sem_unlink,
        "semget" => semget,
        "shmget" => shmget,
        "msgget" => msgget,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_do_not_share_a_name() {
        let host = |namespace: &[u8], name| name_in(namespace, name, SEMAPHORE_NAME_MAX);
        assert_eq!(host(b"one", c"/lock"), host(b"one", c"/lock"));
        assert_ne!(host(b"one", c"/lock"), host(b"two", c"/lock"));
        assert_ne!(host(b"one", c"/lock"), host(b"one", c"lock"));
        assert_eq!(host(b"one", c"/lock").to_bytes().len(), SEMAPHORE_NAME_MAX);
    }

    #[test]
    fn a_name_the_kernel_refuses_is_left_for_it_to_refuse() {
        let long = CString::new(vec![b'q'; SEMAPHORE_NAME_MAX + 1]).unwrap();
        assert_eq!(name_in(b"one", &long, SEMAPHORE_NAME_MAX), long);
        assert_eq!(name_in(b"one", c"", SEMAPHORE_NAME_MAX), c"".to_owned());
    }

    #[test]
    fn a_private_key_stays_private() {
        assert_eq!(key_in(b"one", libc::IPC_PRIVATE), libc::IPC_PRIVATE);
        assert_ne!(key_in(b"one", 42), key_in(b"two", 42));
        assert_ne!(key_in(b"one", 42), libc::IPC_PRIVATE);
    }
}
