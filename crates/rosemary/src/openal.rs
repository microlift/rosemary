//! OpenAL.framework for a guest whose frameworks are this tree's: the [`openal`]
//! crate's MojoAL.

use std::ffi::{CStr, c_char, c_void};

use machish::resolve::{LazyDylib, Resolved};

pub use ::openal::INSTALL_PATHS;

pub fn interposed() -> bool {
    crate::frameworks::using_builtin()
}

pub fn provider() -> LazyDylib {
    let mut lib = LazyDylib::new(INSTALL_PATHS[0], ::openal::load, resolve);
    for name in &INSTALL_PATHS[1..] {
        lib.alias(name);
    }
    // Flat, so every import of every guest passes through here; the claim keeps
    // SDL from being loaded for a name that is not OpenAL's.
    lib.flat(interposed())
        .claims(|symbol| interposed() && symbol.strip_prefix('_').is_some_and(::openal::owns));
    lib
}

/// The address an import or a `dlsym` of the C name `name` should answer.
pub fn symbol(name: &str) -> Option<u64> {
    if !interposed() {
        return None;
    }
    let found = ::openal::symbol(name)?;
    Some(match name {
        "alGetProcAddress" => al_get_proc_address as *const () as u64,
        "alcGetProcAddress" => alc_get_proc_address as *const () as u64,
        _ => found,
    })
}

fn resolve(name: &str) -> Option<Resolved> {
    symbol(name.strip_prefix('_')?).map(Resolved::function)
}

type AlGetProcAddress = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type AlcGetProcAddress = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;

unsafe extern "C" fn al_get_proc_address(name: *const c_char) -> *mut c_void {
    let Some(real) = ::openal::symbol("alGetProcAddress") else {
        return std::ptr::null_mut();
    };
    // SAFETY: MojoAL's own function, with its own prototype and the caller's
    // argument.
    unsafe {
        let real = std::mem::transmute::<usize, AlGetProcAddress>(real as usize);
        published(real(name), name)
    }
}

unsafe extern "C" fn alc_get_proc_address(device: *mut c_void, name: *const c_char) -> *mut c_void {
    let Some(real) = ::openal::symbol("alcGetProcAddress") else {
        return std::ptr::null_mut();
    };
    // SAFETY: as in `al_get_proc_address`.
    unsafe {
        let real = std::mem::transmute::<usize, AlcGetProcAddress>(real as usize);
        published(real(device, name), name)
    }
}

/// MojoAL's answer `found` as the guest may call it: the address an import of
/// `name` binds, recorded so the emulator knows its signature.
///
/// # Safety
///
/// `name` is a C string wherever `found` is not null.
unsafe fn published(found: *mut c_void, name: *const c_char) -> *mut c_void {
    if found.is_null() {
        return found;
    }
    // SAFETY: the caller's obligation.
    let Ok(name) = unsafe { CStr::from_ptr(name) }.to_str() else {
        return std::ptr::null_mut();
    };
    let Some(address) = symbol(name) else {
        return std::ptr::null_mut();
    };
    crate::dyld::describe_host_function(address, name);
    address as usize as *mut c_void
}

#[cfg(test)]
mod tests {
    use crate::abi::{Lookup, table::lookup};

    #[test]
    fn every_entry_point_has_a_signature() {
        for name in ::openal::NAMES {
            let symbol = format!("_{name}");
            assert!(matches!(lookup(0, &symbol), Lookup::Known(_)), "{name}");
        }
    }
}
