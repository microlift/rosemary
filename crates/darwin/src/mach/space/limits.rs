use super::*;
use std::ffi::c_void;

const MACH_PORT_LIMITS_INFO: i32 = 1;
const MACH_PORT_LIMITS_INFO_COUNT: u32 = 1;
const MACH_PORT_QLIMIT_MAX: u32 = 1024;

fn receive_right(name: Name) -> Result<Arc<Receiver>, i32> {
    if name == MACH_PORT_NULL || name == MACH_PORT_DEAD {
        return Err(KERN_INVALID_RIGHT);
    }
    with_right(name, |right| match right {
        Right::Receive(port) => Ok(Arc::clone(&port.receiver)),
        _ => Err(KERN_INVALID_RIGHT),
    })
    .unwrap_or(Err(KERN_INVALID_NAME))
}

/// # Safety
/// For LIMITS_INFO, info points to at least count readable 32-bit words.
pub unsafe extern "C" fn mach_port_set_attributes(
    task: Name,
    name: Name,
    flavor: i32,
    info: *const c_void,
    count: u32,
) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    if flavor != MACH_PORT_LIMITS_INFO {
        return KERN_INVALID_ARGUMENT;
    }
    if count < MACH_PORT_LIMITS_INFO_COUNT {
        return KERN_FAILURE;
    }
    if info.is_null() {
        return KERN_INVALID_ADDRESS;
    }
    // SAFETY: the caller supplies at least one readable natural_t.
    let limit = unsafe { info.cast::<u32>().read_unaligned() };
    if limit > MACH_PORT_QLIMIT_MAX {
        return KERN_INVALID_VALUE;
    }
    let port = match receive_right(name) {
        Ok(port) => port,
        Err(code) => return code,
    };
    match port.set_queue_limit(limit) {
        Ok(()) => KERN_SUCCESS,
        Err(_) => KERN_NOT_SUPPORTED,
    }
}

/// # Safety
/// count is writable; info has room for the count of 32-bit words it supplies.
pub unsafe extern "C" fn mach_port_get_attributes(
    task: Name,
    name: Name,
    flavor: i32,
    info: *mut c_void,
    count: *mut u32,
) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    if flavor != MACH_PORT_LIMITS_INFO {
        return KERN_INVALID_ARGUMENT;
    }
    if count.is_null() {
        return KERN_INVALID_ADDRESS;
    }
    // SAFETY: count is the readable/writable scalar required by the ABI.
    if unsafe { count.read_unaligned() } < MACH_PORT_LIMITS_INFO_COUNT {
        return KERN_FAILURE;
    }
    if name == MACH_PORT_NULL || name == MACH_PORT_DEAD {
        // XNU accepts these names without translating a receive right.
        unsafe { count.write_unaligned(0) };
        return KERN_SUCCESS;
    }
    let port = match receive_right(name) {
        Ok(port) => port,
        Err(code) => return code,
    };
    if info.is_null() {
        return KERN_INVALID_ADDRESS;
    }
    let limit = match port.queue_limit() {
        Ok(limit) => limit,
        Err(_) => return KERN_NOT_SUPPORTED,
    };
    // SAFETY: the caller's output holds one natural_t and a count.
    unsafe {
        info.cast::<u32>().write_unaligned(limit);
        count.write_unaligned(MACH_PORT_LIMITS_INFO_COUNT);
    }
    KERN_SUCCESS
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::super::construction::{PortOptions, mach_port_construct};
    use super::*;

    #[test]
    fn construction_and_attribute_queries_report_the_actual_queue_limit() {
        let options = PortOptions {
            flags: 0x12,
            qlimit: 1024,
            ..PortOptions::default()
        };
        let mut name = 0;
        assert_eq!(
            unsafe { mach_port_construct(TASK_SELF, &options, 0, &mut name) },
            KERN_SUCCESS
        );
        let mut limit = 0;
        let mut count = 1;
        assert_eq!(
            unsafe {
                mach_port_get_attributes(
                    TASK_SELF,
                    name,
                    MACH_PORT_LIMITS_INFO,
                    (&raw mut limit).cast(),
                    &mut count,
                )
            },
            KERN_SUCCESS
        );
        assert_eq!((limit, count), (1024u32, 1));
        let new_limit = 0u32;
        assert_eq!(
            unsafe {
                mach_port_set_attributes(
                    TASK_SELF,
                    name,
                    MACH_PORT_LIMITS_INFO,
                    (&raw const new_limit).cast(),
                    1,
                )
            },
            KERN_SUCCESS
        );
        assert_eq!(receiver(name).unwrap().queue_limit().unwrap(), 0);
        destroy(name);
    }

    #[test]
    fn attribute_validation_preserves_outputs_and_native_error_precedence() {
        let mut count = 0;
        let mut output = 77u32;
        assert_eq!(
            unsafe {
                mach_port_get_attributes(
                    TASK_SELF,
                    MACH_PORT_NULL,
                    1,
                    (&raw mut output).cast(),
                    &mut count,
                )
            },
            KERN_FAILURE
        );
        assert_eq!(output, 77);
        count = 1;
        assert_eq!(
            unsafe {
                mach_port_get_attributes(
                    TASK_SELF,
                    MACH_PORT_NULL,
                    1,
                    (&raw mut output).cast(),
                    &mut count,
                )
            },
            KERN_SUCCESS
        );
        assert_eq!((count, output), (0, 77));
        let invalid_limit = 1025u32;
        assert_eq!(
            unsafe {
                mach_port_set_attributes(
                    TASK_SELF,
                    MACH_PORT_NULL,
                    1,
                    (&raw const invalid_limit).cast(),
                    1,
                )
            },
            KERN_INVALID_VALUE
        );
        assert_eq!(
            unsafe {
                mach_port_set_attributes(
                    TASK_SELF,
                    MACH_PORT_NULL,
                    1,
                    (&raw const invalid_limit).cast(),
                    0,
                )
            },
            KERN_FAILURE
        );
    }
}
