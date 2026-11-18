use std::ffi::{CStr, CString};

pub(crate) const USER: u32 = 0;
pub(crate) const TEMPORARY: u32 = 1;
pub(crate) const CACHE: u32 = 2;
pub(crate) const TRANSLOCATION: u32 = 3;
pub(crate) const TOP: u32 = 0x8000_0000;
pub(crate) const BASE: &[u8] = b"/var/folders/";
pub(crate) const SUBDIRECTORIES: [(&CStr, u32); 4] =
    [(c"0", 0o755), (c"T", 0o700), (c"C", 0o700), (c"X", 0o755)];
const ALPHABET: &[u8; 32] = b"0123456789_bcdfghjklmnpqrstvwxyz";

pub(crate) fn local_name(uid: u32, uuid: &[u8; 16], which: u32) -> Option<CString> {
    if which >= SUBDIRECTORIES.len() as u32 && which != TOP {
        return None;
    }
    let mut payload = [0u8; 20];
    payload[..16].copy_from_slice(uuid);
    payload[16..].copy_from_slice(&uid.to_be_bytes());
    let mut token = [0u8; 32];
    let (mut bits, mut available, mut at) = (0u32, 0u32, 0usize);
    for byte in payload {
        bits = (bits << 8) | u32::from(byte);
        available += 8;
        while available >= 5 {
            available -= 5;
            token[at] = ALPHABET[((bits >> available) & 31) as usize];
            at += 1;
        }
    }
    let mut path = Vec::with_capacity(BASE.len() + token.len() + 4);
    path.extend_from_slice(BASE);
    path.extend_from_slice(&token[..2]);
    path.push(b'/');
    path.extend_from_slice(&token[2..]);
    path.push(b'/');
    if which != TOP {
        path.extend_from_slice(SUBDIRECTORIES[which as usize].0.to_bytes());
        path.push(b'/');
    }
    Some(CString::new(path).expect("base32 directory names have no NUL"))
}

pub(crate) fn valid_suffix(suffix: &[u8]) -> bool {
    suffix != b".."
        && !suffix.starts_with(b"../")
        && !suffix.ends_with(b"/..")
        && !suffix.windows(4).any(|part| part == b"/../")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_compatibility_uuid_has_the_native_directory_name() {
        let uuid = [
            255, 255, 238, 238, 221, 221, 204, 204, 187, 187, 170, 170, 0, 0, 0, 0,
        ];
        assert_eq!(
            local_name(0, &uuid, USER).unwrap().as_bytes(),
            b"/var/folders/zz/zyxvpxvq6csfxvn_n0000000000000/0/"
        );
        assert!(
            local_name(0, &uuid, TOP)
                .unwrap()
                .as_bytes()
                .ends_with(b"0000000000000/")
        );
        assert!(local_name(0, &uuid, u32::MAX).is_none());
    }

    #[test]
    fn suffix_validation_rejects_parent_components_without_rejecting_raw_bytes() {
        for suffix in [b"..".as_slice(), b"../a", b"a/../b", b"a/.."] {
            assert!(!valid_suffix(suffix));
        }
        for suffix in [b"".as_slice(), b"/a", b"a//b", b"a/.../b", b"\xff"] {
            assert!(valid_suffix(suffix));
        }
    }
}
