//! IOKit MIG routines whose requests carry an address in the caller's
//! address space for the kernel to copy a result to. The kernel resolves it
//! in the companion's host task, where guest addresses mean nothing, so the
//! address is swapped for a host buffer and the result copied back after
//! the call.

use crate::kernel::Kernel;
use crate::space::Access;

/// `io_registry_entry_get_property_bin_buf`.
const IO_REGISTRY_ENTRY_GET_PROPERTY_BIN_BUF: u32 = 2889;
/// Header, then the NDR record.
const ARGS: usize = 24 + 8;
/// An inline MIG string: offset and count words, then the bytes padded to 4.
const STRING_WORDS: usize = 8;
const OPTIONS_SIZE: usize = 4;
/// `buf` and `bufsize`, both 64-bit, end the request.
const BUF_ARGS_SIZE: usize = 16;
/// Largest property buffer bounced; IOKit asks with a few KiB and falls back
/// to out-of-line data for larger properties.
const MAX_BUF: u64 = 16 << 20;

/// A guest buffer the kernel writes through a host stand-in.
pub struct Bounce {
    guest: u64,
    host: Vec<u8>,
}

/// Rewrite request `msg` (message id `id`) to use host buffers, returning
/// what to copy back once the kernel has handled it.
pub fn prepare(k: &mut Kernel, id: u32, msg: &mut [u8]) -> Option<Bounce> {
    if id != IO_REGISTRY_ENTRY_GET_PROPERTY_BIN_BUF {
        return None;
    }
    let mut at = ARGS;
    for _ in 0..2 {
        let count = u32::from_le_bytes(msg.get(at + 4..at + 8)?.try_into().ok()?) as usize;
        at += STRING_WORDS + count.next_multiple_of(4);
    }
    at += OPTIONS_SIZE;
    // Only the exact layout: anything else is some other service's message
    // that happens to share the id.
    if msg.len() != at + BUF_ARGS_SIZE {
        return None;
    }
    let guest = u64::from_le_bytes(msg[at..at + 8].try_into().unwrap());
    let size = u64::from_le_bytes(msg[at + 8..at + 16].try_into().unwrap());
    if guest == 0 || size == 0 || size > MAX_BUF {
        return None;
    }
    // Start from the guest's bytes, so those the kernel does not write are
    // left as they were when copied back.
    let mut host = vec![0u8; size as usize];
    k.space().copy_in(guest, &mut host).ok()?;
    msg[at..at + 8].copy_from_slice(&(host.as_ptr() as u64).to_le_bytes());
    Some(Bounce { guest, host })
}

impl Bounce {
    /// The kernel handles a kobject call while sending, so its writes are
    /// done once the send succeeds.
    pub fn finish(self, k: &mut Kernel) {
        let _ = k.space().copy_out(self.guest, &self.host, Access::Write);
    }
}
