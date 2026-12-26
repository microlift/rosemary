//! An image's bytes, shared rather than copied.
//!
//! A universal binary holds every architecture's slice, and a framework such
//! as Firefox's `XUL` runs to hundreds of megabytes. Reading one whole into the
//! heap, then copying out the slice the loader wants, costs every process that
//! links it several times the image's size. [`Bytes`] is a view into one
//! backing - an owned buffer, or with `std` a read-only mapping of the file -
//! so narrowing to a slice is free and the pages stay the file's.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::{Deref, Range};

/// A cheaply cloned view of part of an immutable buffer.
#[derive(Clone)]
pub struct Bytes {
    backing: Arc<dyn AsRef<[u8]> + Send + Sync>,
    range: Range<usize>,
}

impl Bytes {
    /// The part of these bytes that `part` is, which has to lie within them -
    /// as a slice a parser narrowed them to does.
    ///
    /// # Panics
    ///
    /// If `part` is not inside `self`.
    pub fn narrow(&self, part: &[u8]) -> Bytes {
        let whole = self.deref();
        let start = (part.as_ptr() as usize)
            .checked_sub(whole.as_ptr() as usize)
            .filter(|start| start + part.len() <= whole.len())
            .expect("a part of these bytes");
        Bytes {
            backing: self.backing.clone(),
            range: self.range.start + start..self.range.start + start + part.len(),
        }
    }

    /// The whole file at `path`, mapped read-only.
    ///
    /// The file is assumed not to change while it is mapped, as dyld assumes
    /// of an image it has loaded.
    #[cfg(feature = "std")]
    pub fn map(path: impl AsRef<std::path::Path>) -> std::io::Result<Bytes> {
        let mapping = Mapping::open(path.as_ref())?;
        let len = mapping.len;
        Ok(Bytes {
            backing: Arc::new(mapping),
            range: 0..len,
        })
    }
}

impl From<Vec<u8>> for Bytes {
    fn from(bytes: Vec<u8>) -> Self {
        let len = bytes.len();
        Bytes {
            backing: Arc::new(bytes),
            range: 0..len,
        }
    }
}

/// A copy, for a caller that has the bytes only borrowed.
impl From<&[u8]> for Bytes {
    fn from(bytes: &[u8]) -> Self {
        bytes.to_vec().into()
    }
}

/// A copy, for a caller that has the bytes only borrowed.
impl From<&Vec<u8>> for Bytes {
    fn from(bytes: &Vec<u8>) -> Self {
        bytes.clone().into()
    }
}

impl Deref for Bytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &(*self.backing).as_ref()[self.range.clone()]
    }
}

impl AsRef<[u8]> for Bytes {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl core::fmt::Debug for Bytes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Bytes").field("len", &self.len()).finish()
    }
}

#[cfg(feature = "std")]
struct Mapping {
    base: *const u8,
    len: usize,
}

// SAFETY: a read-only mapping this value alone unmaps.
#[cfg(feature = "std")]
unsafe impl Send for Mapping {}
// SAFETY: as above; nothing writes through it.
#[cfg(feature = "std")]
unsafe impl Sync for Mapping {}

#[cfg(feature = "std")]
impl Mapping {
    fn open(path: &std::path::Path) -> std::io::Result<Mapping> {
        use libc::os::fd::AsRawFd;

        let file = std::fs::File::open(path)?;
        let len = usize::try_from(file.metadata()?.len())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::FileTooLarge))?;
        // `mmap` refuses a zero length; an empty file is an empty view.
        if len == 0 {
            return Ok(Mapping {
                base: core::ptr::NonNull::dangling().as_ptr(),
                len,
            });
        }
        // SAFETY: a fresh read-only private mapping of a file this call opened.
        let base = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Mapping {
            base: base.cast(),
            len,
        })
    }
}

#[cfg(feature = "std")]
impl AsRef<[u8]> for Mapping {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: `len` readable bytes at `base`, for as long as `self` lives.
        unsafe { core::slice::from_raw_parts(self.base, self.len) }
    }
}

#[cfg(feature = "std")]
impl Drop for Mapping {
    fn drop(&mut self) {
        if self.len > 0 {
            // SAFETY: the mapping `open` made, unmapped once.
            unsafe { libc::munmap(self.base.cast_mut().cast(), self.len) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrowing_keeps_the_part_and_its_place() {
        let whole = Bytes::from(alloc::vec![1u8, 2, 3, 4, 5]);
        let part = whole.narrow(&whole[1..4]);
        assert_eq!(&*part, &[2, 3, 4]);
        let inner = part.narrow(&part[1..2]);
        assert_eq!(&*inner, &[3]);
    }

    #[test]
    #[should_panic(expected = "a part of these bytes")]
    fn narrowing_to_foreign_bytes_panics() {
        let whole = Bytes::from(alloc::vec![1u8, 2, 3]);
        let other = [9u8; 3];
        let _ = whole.narrow(&other);
    }

    #[cfg(feature = "std")]
    #[test]
    fn a_mapped_file_reads_as_its_contents() {
        let path =
            std::env::temp_dir().join(alloc::format!("machish-bytes-{}", std::process::id()));
        std::fs::write(&path, b"mach-o").unwrap();
        let mapped = Bytes::map(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(&*mapped, b"mach-o");
    }
}
