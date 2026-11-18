//! Place out-of-line port arrays in the receiver's address space.

use super::local;

/// Fresh pages of this task holding `bytes`, which is where a receiver finds
/// out-of-line data and what it later hands to `vm_deallocate`. Zero for no
/// bytes, as Mach gives an empty region no address.
pub fn place(bytes: &[u8]) -> Result<u64, i32> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let address = local::allocate(0, bytes.len() as u64, local::VM_FLAGS_ANYWHERE)?;
    // SAFETY: fresh, writable pages at least `bytes.len()` long, which nothing
    // else knows of yet.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), address as *mut u8, bytes.len()) };
    Ok(address)
}
