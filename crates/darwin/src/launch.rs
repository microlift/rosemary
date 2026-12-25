//! `<launch.h>`, the deprecated interface to launchd.
//!
//! A message is a tree of `launch_data_t`, built and taken apart here. Sending
//! one is refused: the host's own launchd knows nothing of a prefix's jobs, and
//! asking it would answer about the user's.

use std::ffi::{CStr, CString, c_char, c_int, c_longlong};

/// `launch_data_type_t`.
mod kind {
    pub const DICTIONARY: u32 = 1;
    pub const INTEGER: u32 = 4;
    pub const STRING: u32 = 7;
    pub const ERRNO: u32 = 9;
}

/// What a `launch_data_t` points at.
#[derive(Debug)]
pub enum Data {
    Dictionary(Vec<(CString, Box<Data>)>),
    Integer(c_longlong),
    String(CString),
    Errno(c_int),
}

/// `launch_data_t launch_data_alloc(launch_data_type_t)`
///
/// FIXME (ACCURACY): arrays, descriptors, reals, booleans, opaque data and Mach
/// ports are refused with null, which Darwin answers only when out of memory.
unsafe extern "C" fn launch_data_alloc(of: u32) -> *mut Data {
    let data = match of {
        kind::DICTIONARY => Data::Dictionary(Vec::new()),
        kind::INTEGER => Data::Integer(0),
        kind::STRING => Data::String(CString::default()),
        kind::ERRNO => Data::Errno(0),
        _ => {
            crate::errno::set(libc::ENOTSUP);
            return std::ptr::null_mut();
        }
    };
    Box::into_raw(Box::new(data))
}

/// `launch_data_t launch_data_new_string(const char *)`
///
/// # Safety
///
/// `text` is a NUL-terminated string.
unsafe extern "C" fn launch_data_new_string(text: *const c_char) -> *mut Data {
    // SAFETY: the caller's obligation.
    let text = unsafe { CStr::from_ptr(text) }.to_owned();
    Box::into_raw(Box::new(Data::String(text)))
}

/// `void launch_data_free(launch_data_t)`: the value and all it holds.
///
/// # Safety
///
/// `data` is null or a value of this module's that nothing else holds.
unsafe extern "C" fn launch_data_free(data: *mut Data) {
    if !data.is_null() {
        // SAFETY: made by `Box::into_raw`, and the caller gives it up.
        drop(unsafe { Box::from_raw(data) });
    }
}

/// `launch_data_type_t launch_data_get_type(const launch_data_t)`
///
/// # Safety
///
/// `data` is a live value of this module's, as for each function below.
unsafe extern "C" fn launch_data_get_type(data: *const Data) -> u32 {
    match unsafe { &*data } {
        Data::Dictionary(_) => kind::DICTIONARY,
        Data::Integer(_) => kind::INTEGER,
        Data::String(_) => kind::STRING,
        Data::Errno(_) => kind::ERRNO,
    }
}

/// `bool launch_data_dict_insert(launch_data_t, const launch_data_t, const char *)`,
/// which takes `value` over and replaces what the key held.
unsafe extern "C" fn launch_data_dict_insert(
    dict: *mut Data,
    value: *mut Data,
    key: *const c_char,
) -> bool {
    let Data::Dictionary(entries) = (unsafe { &mut *dict }) else {
        return false;
    };
    // SAFETY: a NUL-terminated key, and a value the caller hands over.
    let (key, value) = unsafe { (CStr::from_ptr(key), Box::from_raw(value)) };
    match entries.iter_mut().find(|(name, _)| name.as_c_str() == key) {
        Some((_, held)) => *held = value,
        None => entries.push((key.to_owned(), value)),
    }
    true
}

/// `launch_data_t launch_data_dict_lookup(const launch_data_t, const char *)`,
/// a value the dictionary still owns.
unsafe extern "C" fn launch_data_dict_lookup(dict: *mut Data, key: *const c_char) -> *mut Data {
    let Data::Dictionary(entries) = (unsafe { &mut *dict }) else {
        return std::ptr::null_mut();
    };
    // SAFETY: the caller's obligation.
    let key = unsafe { CStr::from_ptr(key) };
    entries
        .iter_mut()
        .find(|(name, _)| name.as_c_str() == key)
        .map_or(std::ptr::null_mut(), |(_, value)| &raw mut **value)
}

/// `long long launch_data_get_integer(const launch_data_t)`
unsafe extern "C" fn launch_data_get_integer(data: *const Data) -> c_longlong {
    match unsafe { &*data } {
        Data::Integer(value) => *value,
        _ => 0,
    }
}

/// `int launch_data_get_errno(const launch_data_t)`
unsafe extern "C" fn launch_data_get_errno(data: *const Data) -> c_int {
    match unsafe { &*data } {
        Data::Errno(value) => *value,
        _ => 0,
    }
}

/// `launch_data_t launch_msg(const launch_data_t)`
///
/// FIXME (ACCURACY): the prefix's launchd does not answer this interface, so
/// every message fails as one that could not be sent.
unsafe extern "C" fn launch_msg(_message: *const Data) -> *mut Data {
    crate::errno::set(libc::ENOTSUP);
    std::ptr::null_mut()
}

exports::exports! {
    functions in crate::library::XPC {
        "launch_data_alloc" => launch_data_alloc,
        "launch_data_new_string" => launch_data_new_string,
        "launch_data_free" => launch_data_free,
        "launch_data_get_type" => launch_data_get_type,
        "launch_data_dict_insert" => launch_data_dict_insert,
        "launch_data_dict_lookup" => launch_data_dict_lookup,
        "launch_data_get_integer" => launch_data_get_integer,
        "launch_data_get_errno" => launch_data_get_errno,
        "launch_msg" => launch_msg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dictionary_replaces_the_value_of_a_key() {
        // SAFETY: live values of this module's, freed once with their owner.
        unsafe {
            let dict = launch_data_alloc(kind::DICTIONARY);
            for text in [c"first", c"second"] {
                let value = launch_data_new_string(text.as_ptr());
                assert!(launch_data_dict_insert(dict, value, c"Label".as_ptr()));
            }
            let held = launch_data_dict_lookup(dict, c"Label".as_ptr());
            assert_eq!(launch_data_get_type(held), kind::STRING);
            assert!(matches!(&*held, Data::String(text) if text.as_c_str() == c"second"));
            assert!(launch_data_dict_lookup(dict, c"PID".as_ptr()).is_null());
            launch_data_free(dict);
        }
    }
}
