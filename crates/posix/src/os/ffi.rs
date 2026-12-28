//! Text as bytes, which on Windows are UTF-8 as long as the text is Unicode.

use std::ffi::{OsStr, OsString};

pub trait OsStrExt {
    fn from_bytes(bytes: &[u8]) -> &Self;
    fn as_bytes(&self) -> &[u8];
}

impl OsStrExt for OsStr {
    fn from_bytes(bytes: &[u8]) -> &Self {
        match str::from_utf8(bytes) {
            Ok(text) => OsStr::new(text),
            // Nothing on this host can have such a name, and the answer has to outlive
            // this call.
            Err(_) => OsStr::new(Box::leak(
                String::from_utf8_lossy(bytes).into_owned().into_boxed_str(),
            )),
        }
    }

    fn as_bytes(&self) -> &[u8] {
        self.as_encoded_bytes()
    }
}

pub trait OsStringExt {
    fn from_vec(bytes: Vec<u8>) -> Self;
    fn into_vec(self) -> Vec<u8>;
}

impl OsStringExt for OsString {
    fn from_vec(bytes: Vec<u8>) -> Self {
        String::from_utf8(bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
            .into()
    }

    fn into_vec(self) -> Vec<u8> {
        self.into_encoded_bytes()
    }
}
