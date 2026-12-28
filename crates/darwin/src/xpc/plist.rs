use std::ffi::CString;

use super::collection::{Array, Dictionary};
use super::object::{self, Handle, Value, bool_object, new};
use crate::plist::{self, Value as Plist};

/// `xpc_object_t xpc_create_from_plist(const void *data, size_t length)`.
///
/// # Safety
///
/// `data` addresses `length` readable bytes, or is null.
pub unsafe extern "C" fn xpc_create_from_plist(data: *const u8, length: usize) -> Handle {
    if data.is_null() || length == 0 {
        return 0;
    }
    // SAFETY: the caller's buffer, borrowed only for the parse.
    let bytes = unsafe { object::slice(data, length) };
    plist::parse(bytes).ok().and_then(from_plist).unwrap_or(0)
}

// libxpc uses the C string prefix for both keys and values.
fn plist_string(mut text: String) -> CString {
    if let Some(end) = text.find('\0') {
        text.truncate(end);
    }
    CString::new(text).expect("the prefix ends before the first NUL")
}

fn from_plist(value: Plist) -> Option<Handle> {
    let value = match value {
        Plist::Null => Value::Null,
        Plist::Bool(v) => return Some(bool_object(v)),
        Plist::Integer(v) => Value::Int64(v),
        Plist::Real(v) => Value::Double(v),
        Plist::String(s) => Value::String(plist_string(s)),
        Plist::Data(bytes) => Value::Data(bytes.into()),
        Plist::Date(seconds) => {
            // Plists count seconds from 2001, XPC counts nanoseconds from 1970.
            const CF_EPOCH_NS: i128 = 978_307_200_000_000_000;
            if !seconds.is_finite() {
                return None;
            }
            let nanos = (seconds * 1e9).round() as i128;
            Value::Date(i64::try_from(nanos.checked_add(CF_EPOCH_NS)?).ok()?)
        }
        Plist::Array(items) => {
            let array = Array::new();
            for item in items {
                array.push_owned(from_plist(item)?);
            }
            Value::Array(array)
        }
        Plist::Dictionary(entries) => {
            let dictionary = Dictionary::new();
            for (key, value) in entries {
                let key = plist_string(key);
                dictionary.set_owned(&key, from_plist(value)?);
            }
            Value::Dictionary(dictionary)
        }
        Plist::Uid(_) | Plist::Unsupported(_) => return None,
    };
    Some(new(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xpc::collection::*;
    use std::ffi::CStr;

    fn create(bytes: &[u8]) -> Handle {
        // SAFETY: the slice lives through the call.
        unsafe { xpc_create_from_plist(bytes.as_ptr(), bytes.len()) }
    }

    #[test]
    fn nameservers_survive_the_plist_buffer() {
        let xml = br#"<plist version="1.0"><dict><key>NameServers</key>
            <array><string>192.0.2.1</string></array></dict></plist>"#;
        let binary = plist::write_binary(&plist::parse(xml).unwrap());
        for bytes in [xml.to_vec(), binary] {
            let resolver = create(&bytes);
            drop(bytes);
            // SAFETY: the resolver owns the array and its string.
            unsafe {
                let servers = xpc_dictionary_get_array(resolver, c"NameServers".as_ptr());
                let server = xpc_array_get_string(servers, 0);
                assert!(!server.is_null());
                assert_eq!(CStr::from_ptr(server), c"192.0.2.1");
                object::release(resolver);
            }
        }
    }

    #[test]
    fn binary_plist_scalars_keep_their_types() {
        let items = Plist::Array(vec![
            Plist::Bool(true),
            Plist::Integer(-7),
            Plist::Real(1.5),
            Plist::Date(0.25),
            Plist::Data(vec![0, 255]),
        ]);
        let array = create(&plist::write_binary(&items));
        // SAFETY: the array owns its elements until released.
        unsafe {
            assert_eq!(xpc_array_get_value(array, 0), bool_object(true));
            assert_eq!(xpc_array_get_int64(array, 1), -7);
            assert_eq!(xpc_array_get_double(array, 2), 1.5);
            assert_eq!(xpc_array_get_date(array, 3), 978_307_200_250_000_000);
            let mut len = 0;
            let data = xpc_array_get_data(array, 4, &mut len);
            assert_eq!(object::slice(data, len), &[0, 255]);
            object::release(array);
        }
    }

    #[test]
    fn spaced_empty_elements_keep_proxy_settings() {
        let proxy = create(
            br#"<plist version="1.0"><dict>
            <key>HTTPEnable</key><true />
            <key>HTTPPort</key><integer>8080</integer>
            <key>HTTPProxy</key><string />
        </dict></plist>"#,
        );
        // SAFETY: the dictionary owns its values until released.
        unsafe {
            assert_eq!(xpc_dictionary_get_count(proxy), 3);
            assert!(xpc_dictionary_get_bool(proxy, c"HTTPEnable".as_ptr()));
            assert_eq!(xpc_dictionary_get_int64(proxy, c"HTTPPort".as_ptr()), 8080);
            object::release(proxy);
        }
    }

    #[test]
    fn incomplete_or_mismatched_dictionaries_do_not_return_partial_settings() {
        for xml in [
            "<plist><dict><key>a</key><true/><key>b</key></dict></plist>",
            "<plist><dict><key>a</key><true/></array></plist>",
            "<plist><dict><key>a</key><key>b</key><true/></dict></plist>",
            "<plist><dict><key>a</key><true/></dict>",
        ] {
            assert_eq!(create(xml.as_bytes()), 0, "{xml}");
        }
    }

    #[test]
    fn binary_strings_end_at_the_first_nul() {
        let settings =
            Plist::Dictionary([("host\0suffix".into(), Plist::String("a\0b".into()))].into());
        let dict = create(&plist::write_binary(&settings));
        // SAFETY: the dictionary owns the string until released.
        unsafe {
            let host = xpc_dictionary_get_string(dict, c"host".as_ptr());
            assert!(!host.is_null());
            assert_eq!(CStr::from_ptr(host), c"a");
            object::release(dict);
        }
    }

    #[test]
    fn invalid_or_unrepresentable_plists_return_null() {
        assert_eq!(create(b""), 0);
        assert_eq!(create(b"not a plist"), 0);
        assert_eq!(create(b"bplist00"), 0);
        for item in [Plist::Uid(1), Plist::Date(f64::NAN)] {
            let array = Plist::Array(vec![Plist::Integer(1), item]);
            assert_eq!(create(&plist::write_binary(&array)), 0);
        }
    }
}
