//! Darwin's own malloc zones, on a macOS host: libsystem_malloc's, apart from
//! the calls that name a task, whose ports here are this crate's.

use std::ffi::{c_int, c_uint};

use crate::mach::kern::{KERN_FAILURE, KERN_SUCCESS};
use crate::mach::space;

/// `memory_reader_t *`, which reads another task's memory.
type Reader = Option<unsafe extern "C" fn(u32, usize, usize, *mut *mut u8) -> c_int>;

unsafe extern "C" {
    fn malloc_get_all_zones(
        task: libc::mach_port_t,
        reader: Reader,
        addresses: *mut *mut usize,
        count: *mut c_uint,
    ) -> c_int;
}

/// `kern_return_t malloc_get_all_zones(task_t, memory_reader_t *,
/// vm_address_t **addresses, unsigned *count)`.
///
/// This task's zones need no reader: they are here to be read. The default
/// zone is made by the first allocation, which has long happened.
///
/// FIXME (ACCURACY): another task's zones are not read.
unsafe extern "C" fn get_all_zones(
    task: u32,
    _reader: Reader,
    addresses: *mut *mut usize,
    count: *mut c_uint,
) -> c_int {
    if task != space::TASK_SELF && task != space::MACH_PORT_NULL {
        return KERN_FAILURE;
    }
    // SAFETY: the caller's two out-parameters; a null task is this one.
    match unsafe { malloc_get_all_zones(0, None, addresses, count) } {
        0 => KERN_SUCCESS,
        failed => failed,
    }
}

exports::exports! {
    functions in crate::library::SYSTEM_MALLOC {
        "malloc_get_all_zones" => get_all_zones,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chromium's PartitionAlloc looks for the default zone this way.
    #[test]
    fn this_task_s_zones_are_found_by_its_guest_port() {
        let (mut zones, mut count) = (std::ptr::null_mut(), 0);
        // SAFETY: two live out-parameters.
        let r = unsafe { get_all_zones(space::TASK_SELF, None, &mut zones, &mut count) };
        assert_eq!(r, KERN_SUCCESS);
        assert!(count > 0 && !zones.is_null());
    }
}
