//! The fonts Windows has registered.

use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegEnumValueW,
    RegOpenKeyExW,
};

const FONTS_KEY: &str = "Software\\Microsoft\\Windows NT\\CurrentVersion\\Fonts\0";
/// The longest name a registry value can have, and its NUL.
const NAME_CAPACITY: usize = 16384;
/// The longest path Windows takes.
const PATH_CAPACITY: usize = 32768;

struct Key(HKEY);

impl Key {
    fn open(root: HKEY) -> Option<Key> {
        let path: Vec<u16> = FONTS_KEY.encode_utf16().collect();
        let mut key = std::ptr::null_mut();
        // SAFETY: a NUL-terminated path and a place for the key.
        let status = unsafe { RegOpenKeyExW(root, path.as_ptr(), 0, KEY_READ, &mut key) };
        (status == ERROR_SUCCESS).then_some(Key(key))
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: a key this value opened, closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

/// The file of each font installed for everyone, then for this user.
pub(crate) fn fonts() -> Vec<String> {
    let mut found: Vec<String> = [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER]
        .into_iter()
        .filter_map(Key::open)
        .flat_map(|key| files(&key))
        .collect();
    found.sort();
    // One value for each face of a collection.
    found.dedup();
    found
}

fn files(key: &Key) -> Vec<String> {
    let mut name = vec![0u16; NAME_CAPACITY];
    let mut data = vec![0u16; PATH_CAPACITY];
    let mut files = Vec::new();
    for index in 0.. {
        let mut name_length = name.len() as u32;
        let mut size = size_of_val(&data[..]) as u32;
        let mut kind = 0;
        // SAFETY: an open key, and buffers with their lengths.
        let status = unsafe {
            RegEnumValueW(
                key.0,
                index,
                name.as_mut_ptr(),
                &mut name_length,
                std::ptr::null(),
                &mut kind,
                data.as_mut_ptr().cast(),
                &mut size,
            )
        };
        match status {
            ERROR_SUCCESS if kind == REG_SZ => {
                let text = &data[..size as usize / size_of::<u16>()];
                let end = text
                    .iter()
                    .position(|&unit| unit == 0)
                    .unwrap_or(text.len());
                files.push(located(&String::from_utf16_lossy(&text[..end])));
            }
            ERROR_SUCCESS | ERROR_MORE_DATA => {}
            _ => break,
        }
    }
    files
}

/// A value with no folder names a file of Windows' own.
fn located(value: &str) -> String {
    if value.contains(['\\', '/']) {
        return value.to_string();
    }
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    format!("{root}\\Fonts\\{value}")
}
