use super::*;

const MPO_CONTEXT_AS_GUARD: u32 = 0x01;
const MPO_QLIMIT: u32 = 0x02;
const MPO_TEMPOWNER: u32 = 0x04;
const MPO_IMPORTANCE_RECEIVER: u32 = 0x08;
const MPO_INSERT_SEND_RIGHT: u32 = 0x10;
const MPO_STRICT: u32 = 0x20;
const MPO_DENAP_RECEIVER: u32 = 0x40;
const MPO_IMMOVABLE_RECEIVE: u32 = 0x80;
const MPO_FILTER_MSG: u32 = 0x100;
const MPO_TG_BLOCK_TRACKING: u32 = 0x200;
const MPO_SERVICE_PORT: u32 = 0x400;
const MPO_CONNECTION_PORT: u32 = 0x800;
const REPLY_POLICIES: u32 = 0xf000;
const MACH_PORT_QLIMIT_MAX: u32 = 1024;

/// `mach_port_options_t`, including its sixteen-byte trailing union.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PortOptions {
    pub flags: u32,
    pub qlimit: u32,
    pub reserved: [u64; 2],
}

/// # Safety
/// `options` is readable and `out` is a writable port name.
pub unsafe extern "C" fn mach_port_construct(
    task: Name,
    options: *const PortOptions,
    context: u64,
    out: *mut Name,
) -> i32 {
    if options.is_null() || out.is_null() {
        return KERN_INVALID_ADDRESS;
    }
    // SAFETY: the caller supplies the native twenty-four-byte options structure.
    let options = unsafe { options.read_unaligned() };
    for group in [
        MPO_TG_BLOCK_TRACKING | MPO_SERVICE_PORT | MPO_CONNECTION_PORT,
        REPLY_POLICIES,
    ] {
        if (options.flags & group).count_ones() > 1 {
            return KERN_INVALID_ARGUMENT;
        }
    }
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    if options.flags & MPO_QLIMIT != 0 && options.qlimit > MACH_PORT_QLIMIT_MAX {
        return KERN_INVALID_VALUE;
    }
    // FIXME (ACCURACY): guarded and policy ports need additional transport support.
    // Strict/immovable flags have no effect without CONTEXT_AS_GUARD on XNU.
    let ignored = MPO_STRICT | MPO_IMMOVABLE_RECEIVE;
    let policies = MPO_CONTEXT_AS_GUARD
        | MPO_TEMPOWNER
        | MPO_IMPORTANCE_RECEIVER
        | MPO_DENAP_RECEIVER
        | MPO_FILTER_MSG
        | MPO_TG_BLOCK_TRACKING
        | MPO_SERVICE_PORT
        | MPO_CONNECTION_PORT
        | REPLY_POLICIES;
    if options.flags & policies & !ignored != 0 {
        return KERN_NOT_SUPPORTED;
    }
    let receiver = match Receiver::bind() {
        Ok(receiver) => receiver,
        Err(_) => return KERN_RESOURCE_SHORTAGE,
    };
    if options.flags & MPO_QLIMIT != 0 && receiver.set_queue_limit(options.qlimit).is_err() {
        return KERN_NOT_SUPPORTED;
    }
    let mut port = ReceiveRight::new(receiver);
    port.receiver.set_context(context);
    if options.flags & MPO_INSERT_SEND_RIGHT != 0 {
        let Some(claim) = super::super::wire::claim(port.receiver.address()) else {
            return KERN_RESOURCE_SHORTAGE;
        };
        port.send_refs = 1;
        port.claim = Some(claim);
    }
    let name = insert(Right::Receive(port));
    // SAFETY: the caller's name output is written only after successful construction.
    unsafe { out.write(name) };
    KERN_SUCCESS
}

/// # Safety
/// This matches the native scalar ABI and does not dereference guest pointers.
pub unsafe extern "C" fn mach_port_destruct(
    task: Name,
    name: Name,
    send_delta: i32,
    _guard: u64,
) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    with(|space| {
        let Some(held) = space.names.get_mut(&name) else {
            return KERN_INVALID_NAME;
        };
        let Right::Receive(port) = held else {
            return KERN_INVALID_RIGHT;
        };
        if send_delta != 0 && port.send_refs == 0 {
            return KERN_INVALID_RIGHT;
        }
        if send_delta > 0 {
            return KERN_INVALID_VALUE;
        }
        port.send_refs = match modified_refs(port.send_refs, send_delta) {
            Ok(refs) => refs,
            Err(error) => return error,
        };
        remove_receive(space, name)
    })
}

/// # Safety
/// `out` is writable for the native sixty-four-bit context.
pub unsafe extern "C" fn mach_port_get_context(task: Name, name: Name, out: *mut u64) -> i32 {
    if out.is_null() {
        return KERN_INVALID_ADDRESS;
    }
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    if matches!(name, MACH_PORT_NULL | MACH_PORT_DEAD) {
        return KERN_INVALID_RIGHT;
    }
    with(|space| match space.names.get(&name) {
        Some(Right::Receive(port)) => {
            // SAFETY: the caller's context output.
            unsafe { out.write(port.receiver.context()) };
            KERN_SUCCESS
        }
        Some(_) => KERN_INVALID_RIGHT,
        None => KERN_INVALID_NAME,
    })
}

pub extern "C" fn mach_port_set_context(task: Name, name: Name, context: u64) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    if matches!(name, MACH_PORT_NULL | MACH_PORT_DEAD) {
        return KERN_INVALID_RIGHT;
    }
    with(|space| match space.names.get_mut(&name) {
        Some(Right::Receive(port)) => {
            port.receiver.set_context(context);
            KERN_SUCCESS
        }
        Some(_) => KERN_INVALID_RIGHT,
        None => KERN_INVALID_NAME,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs(name: Name, kind: u32) -> u32 {
        let mut value = 0;
        assert_eq!(
            unsafe { mach_port_get_refs(TASK_SELF, name, kind, &mut value) },
            KERN_SUCCESS
        );
        value
    }

    #[test]
    fn construct_keeps_receive_and_send_under_one_name_with_a_native_context() {
        assert_eq!(size_of::<PortOptions>(), 24);
        assert_eq!(align_of::<PortOptions>(), 8);
        let options = PortOptions {
            flags: MPO_INSERT_SEND_RIGHT,
            qlimit: 1,
            ..PortOptions::default()
        };
        let mut name = 0;
        assert_eq!(
            unsafe { mach_port_construct(TASK_SELF, &options, 0xfedc_ba98_7654_3210, &mut name) },
            KERN_SUCCESS
        );
        assert!(receiver(name).is_some());
        assert_eq!(refs(name, RIGHT_RECEIVE), 1);
        assert_eq!(refs(name, RIGHT_SEND), 1);
        let mut bits = 0;
        assert_eq!(
            unsafe { mach_port_type(TASK_SELF, name, &mut bits) },
            KERN_SUCCESS
        );
        assert_eq!(bits, type_of(RIGHT_RECEIVE) | type_of(RIGHT_SEND));
        let mut context = 0;
        assert_eq!(
            unsafe { mach_port_get_context(TASK_SELF, name, &mut context) },
            KERN_SUCCESS
        );
        assert_eq!(context, 0xfedc_ba98_7654_3210);
        assert_eq!(mach_port_set_context(TASK_SELF, name, 42), KERN_SUCCESS);
        assert_eq!(
            unsafe { mach_port_get_context(TASK_SELF, name, &mut context) },
            KERN_SUCCESS
        );
        assert_eq!(context, 42);
        assert_eq!(
            unsafe { mach_port_destruct(TASK_SELF, name, 0, 999) },
            KERN_SUCCESS
        );
        assert!(receiver(name).is_none());
        assert_eq!(refs(name, RIGHT_DEAD_NAME), 1);
        assert_eq!(mach_port_deallocate(TASK_SELF, name), KERN_SUCCESS);
    }

    #[test]
    fn destruct_validates_send_delta_before_changing_receive_ownership() {
        let options = PortOptions {
            flags: MPO_INSERT_SEND_RIGHT,
            ..PortOptions::default()
        };
        let mut name = 0;
        assert_eq!(
            unsafe { mach_port_construct(TASK_SELF, &options, 0, &mut name) },
            KERN_SUCCESS
        );
        assert_eq!(
            unsafe { mach_port_destruct(TASK_SELF, name, 1, 0) },
            KERN_INVALID_VALUE
        );
        assert_eq!(
            unsafe { mach_port_destruct(TASK_SELF, name, -2, 0) },
            KERN_INVALID_VALUE
        );
        assert!(receiver(name).is_some());
        assert_eq!(refs(name, RIGHT_SEND), 1);
        assert_eq!(
            unsafe { mach_port_destruct(TASK_SELF, name, -1, 0) },
            KERN_SUCCESS
        );
        assert!(with_right(name, |_| ()).is_none());
    }

    #[test]
    fn make_send_and_copy_send_preserve_receive_and_moving_it_preserves_sends() {
        let mut name = 0;
        assert_eq!(
            unsafe { mach_port_allocate(TASK_SELF, RIGHT_RECEIVE, &mut name) },
            KERN_SUCCESS
        );
        assert_eq!(
            mach_port_insert_right(TASK_SELF, name, name, super::super::super::msg::COPY_SEND),
            KERN_INVALID_RIGHT
        );
        assert_eq!(
            mach_port_insert_right(TASK_SELF, name, name, super::super::super::msg::MAKE_SEND),
            KERN_SUCCESS
        );
        assert_eq!(
            mach_port_insert_right(TASK_SELF, name, name, super::super::super::msg::COPY_SEND),
            KERN_SUCCESS
        );
        assert!(receiver(name).is_some());
        assert_eq!(refs(name, RIGHT_SEND), 2);
        let moved = move_receive(name).unwrap();
        assert!(receiver(name).is_none());
        assert_eq!(refs(name, RIGHT_SEND), 2);
        assert_eq!(insert_receive(moved), name);
        assert!(receiver(name).is_some());
        assert_eq!(
            mach_port_mod_refs(TASK_SELF, name, RIGHT_SEND, -2),
            KERN_SUCCESS
        );
        assert_eq!(refs(name, RIGHT_SEND), 0);
        assert_eq!(refs(name, RIGHT_RECEIVE), 1);
        assert_eq!(mach_port_destroy(TASK_SELF, name), KERN_SUCCESS);
    }

    #[test]
    fn invalid_queue_limit_and_conflicting_policies_preserve_the_output_name() {
        let mut out = 0xaabb_ccdd;
        let options = PortOptions {
            flags: MPO_QLIMIT,
            qlimit: MACH_PORT_QLIMIT_MAX + 1,
            ..PortOptions::default()
        };
        assert_eq!(
            unsafe { mach_port_construct(TASK_SELF, &options, 0, &mut out) },
            KERN_INVALID_VALUE
        );
        assert_eq!(out, 0xaabb_ccdd);
        let options = PortOptions {
            flags: MPO_SERVICE_PORT | MPO_CONNECTION_PORT,
            ..PortOptions::default()
        };
        assert_eq!(
            unsafe { mach_port_construct(TASK_SELF, &options, 0, &mut out) },
            KERN_INVALID_ARGUMENT
        );
        assert_eq!(out, 0xaabb_ccdd);
    }

    #[test]
    fn send_references_peg_at_the_native_limit_until_removed_together() {
        let options = PortOptions {
            flags: MPO_INSERT_SEND_RIGHT,
            ..PortOptions::default()
        };
        let mut name = 0;
        assert_eq!(
            unsafe { mach_port_construct(TASK_SELF, &options, 0, &mut name) },
            KERN_SUCCESS
        );
        assert_eq!(
            mach_port_mod_refs(TASK_SELF, name, RIGHT_SEND, UREFS_MAX as i32),
            KERN_SUCCESS
        );
        assert_eq!(refs(name, RIGHT_SEND), UREFS_MAX);
        assert_eq!(mach_port_deallocate(TASK_SELF, name), KERN_SUCCESS);
        assert_eq!(
            mach_port_mod_refs(TASK_SELF, name, RIGHT_SEND, -1),
            KERN_SUCCESS
        );
        assert_eq!(refs(name, RIGHT_SEND), UREFS_MAX);
        assert_eq!(
            mach_port_mod_refs(TASK_SELF, name, RIGHT_SEND, -(UREFS_MAX as i32)),
            KERN_SUCCESS
        );
        assert_eq!(refs(name, RIGHT_SEND), 0);
        assert_eq!(refs(name, RIGHT_RECEIVE), 1);
        assert_eq!(refs(MACH_PORT_NULL, RIGHT_SEND), 1);
        assert_eq!(refs(MACH_PORT_DEAD, RIGHT_SEND_ONCE), 1);
        assert_eq!(
            unsafe { mach_port_destruct(TASK_SELF, name, -1, 0) },
            KERN_INVALID_RIGHT
        );
        assert_eq!(
            unsafe { mach_port_destruct(TASK_SELF, name, 0, 0) },
            KERN_SUCCESS
        );
    }
}
