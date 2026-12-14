//! Shared cache slide info, applied as the kernel populates each page.
//!
//! Only version 5 (`dyld_cache_slide_info5`, arm64e since macOS 14) is
//! implemented; other versions are rejected when the cache is mapped.

/// `DYLD_CACHE_SLIDE_V5_PAGE_ATTR_NO_REBASE`.
const PAGE_NO_REBASE: u16 = 0xffff;
const HEADER_SIZE: usize = 24;
/// Chain links count in 8-byte strides; page starts are byte offsets.
const STRIDE: usize = 8;

const RUNTIME_OFFSET_MASK: u64 = (1 << 34) - 1;
const HIGH8_SHIFT: u32 = 34;
const HIGH8_MASK: u64 = 0xff;
/// Both formats put `next` after 52 bits: 34 + 8 + 10 plain, 34 + 16 + 1 + 1 authenticated.
const NEXT_SHIFT: u32 = 52;
const NEXT_MASK: u64 = 0x7ff;
const AUTH_BIT: u64 = 1 << 63;

#[derive(Debug)]
pub struct SlideInfo {
    pub page_size: u64,
    value_add: u64,
    page_starts: Vec<u16>,
    slide: u64,
    /// File offset of the mapping this slide info describes.
    pub mapping_offset: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SlideError {
    UnsupportedVersion(u32),
    Truncated,
}

impl SlideInfo {
    pub fn parse(bytes: &[u8], slide: u64, mapping_offset: u64) -> Result<Self, SlideError> {
        let u32_at = |o: usize| -> Result<u32, SlideError> {
            Ok(u32::from_le_bytes(
                bytes
                    .get(o..o + 4)
                    .ok_or(SlideError::Truncated)?
                    .try_into()
                    .unwrap(),
            ))
        };
        let version = u32_at(0)?;
        if version != 5 {
            return Err(SlideError::UnsupportedVersion(version));
        }
        let page_size = u64::from(u32_at(4)?);
        let count = u32_at(8)? as usize;
        let value_add = u64::from_le_bytes(
            bytes
                .get(16..24)
                .ok_or(SlideError::Truncated)?
                .try_into()
                .unwrap(),
        );
        let starts = bytes
            .get(HEADER_SIZE..HEADER_SIZE + count * 2)
            .ok_or(SlideError::Truncated)?;
        Ok(SlideInfo {
            page_size,
            value_add,
            page_starts: starts
                .chunks(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect(),
            slide,
            mapping_offset,
        })
    }

    /// Rebase the pointer chain of slide page `index`, whose bytes are `page`.
    ///
    /// FIXME (ACCURACY): authenticated pointers are written unsigned, which is
    /// only correct while the guest runs with pointer authentication disabled.
    pub fn apply(&self, index: usize, page: &mut [u8]) {
        let Some(&start) = self.page_starts.get(index) else {
            return;
        };
        if start == PAGE_NO_REBASE {
            return;
        }
        let mut off = usize::from(start);
        while off + 8 <= page.len() {
            let raw = u64::from_le_bytes(page[off..off + 8].try_into().unwrap());
            let target = (raw & RUNTIME_OFFSET_MASK) + self.value_add + self.slide;
            let value = if raw & AUTH_BIT != 0 {
                target
            } else {
                target | (((raw >> HIGH8_SHIFT) & HIGH8_MASK) << 56)
            };
            page[off..off + 8].copy_from_slice(&value.to_le_bytes());
            let next = ((raw >> NEXT_SHIFT) & NEXT_MASK) as usize;
            if next == 0 {
                break;
            }
            off += next * STRIDE;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(starts: &[u16], slide: u64) -> SlideInfo {
        let mut b = Vec::new();
        b.extend(5u32.to_le_bytes());
        b.extend(0x4000u32.to_le_bytes());
        b.extend((starts.len() as u32).to_le_bytes());
        b.extend(0u32.to_le_bytes());
        b.extend(0x1_8000_0000u64.to_le_bytes());
        for s in starts {
            b.extend(s.to_le_bytes());
        }
        SlideInfo::parse(&b, slide, 0).unwrap()
    }

    #[test]
    fn rebases_a_chain_of_plain_and_authenticated_pointers() {
        let info = info(&[8], 0x4000);
        let mut page = vec![0u8; 0x40];
        // Plain pointer at 8: offset 0x100, high8 0xab, next 2 strides.
        let plain: u64 = 0x100 | (0xab << HIGH8_SHIFT) | (2 << NEXT_SHIFT);
        // Authenticated pointer at 24: offset 0x200, end of chain.
        let auth = 0x200 | AUTH_BIT;
        page[8..16].copy_from_slice(&plain.to_le_bytes());
        page[24..32].copy_from_slice(&auth.to_le_bytes());
        info.apply(0, &mut page);
        let at = |o: usize| u64::from_le_bytes(page[o..o + 8].try_into().unwrap());
        assert_eq!(at(8), 0xab00_0001_8000_4100);
        assert_eq!(at(24), 0x1_8000_4200);
    }

    #[test]
    fn rebases_a_cache_auth_pointer_and_follows_its_link() {
        // An authenticated pointer as it sits in the macOS 27 cache file:
        // diversity 0x9abf, address-diversified, data key, next 1.
        let raw: u64 = 0x801e_6afc_6212_6e90;
        let info = info(&[0], 0x2000_0000);
        let mut page = vec![0u8; 0x10];
        page[..8].copy_from_slice(&raw.to_le_bytes());
        let tail = 0x10u64;
        page[8..].copy_from_slice(&tail.to_le_bytes());
        info.apply(0, &mut page);
        let at = |o: usize| u64::from_le_bytes(page[o..o + 8].try_into().unwrap());
        assert_eq!(at(0), 0x2_0212_6e90);
        assert_eq!(at(8), 0x1_a000_0010);
    }

    #[test]
    fn leaves_no_rebase_pages_alone() {
        let info = info(&[PAGE_NO_REBASE], 0x4000);
        let mut page = vec![0x5a; 0x40];
        info.apply(0, &mut page);
        assert!(page.iter().all(|&b| b == 0x5a));
    }

    #[test]
    fn rejects_other_versions() {
        let mut b = vec![0u8; HEADER_SIZE];
        b[0] = 3;
        assert_eq!(
            SlideInfo::parse(&b, 0, 0).unwrap_err(),
            SlideError::UnsupportedVersion(3)
        );
    }
}
