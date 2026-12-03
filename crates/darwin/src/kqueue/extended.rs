use super::*;

pub(super) const KEVENT_FLAG_IMMEDIATE: u32 = 0x1;
pub(super) const KEVENT_FLAG_ERROR_EVENTS: u32 = 0x2;
const KEVENT_FLAG_WORKQ: u32 = 0x20;
const KEVENT_ID_FLAGS: u32 = 0x60400;
const MACH_RCV_LARGE: u32 = 0x4;
const MACH_RCV_LARGE_IDENTITY: u32 = 0x8;
const MACH_MSG_STRICT_REPLY: u32 = 0x200;
const MACH_RCV_VOUCHER: u32 = 0x800;
const MACH_RCV_SYNC_PEEK: u32 = 0x8000;
const MACH_RCV_TRAILER_MASK: u32 = 0x0f00_0000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Kevent64 {
    pub ident: u64,
    pub filter: i16,
    pub flags: u16,
    pub fflags: u32,
    pub data: i64,
    pub udata: u64,
    pub ext: [u64; 2],
}

pub(super) trait Event: Copy {
    const EXTENDED: bool;
    fn event(self) -> Kevent;
    fn extensions(self) -> Option<[u64; 2]>;
    fn from_event(event: Kevent, ext: Option<[u64; 2]>) -> Self;
}

impl Event for Kevent {
    const EXTENDED: bool = false;
    fn event(self) -> Kevent {
        self
    }
    fn extensions(self) -> Option<[u64; 2]> {
        None
    }
    fn from_event(event: Kevent, _ext: Option<[u64; 2]>) -> Self {
        event
    }
}

impl Event for Kevent64 {
    const EXTENDED: bool = true;
    fn event(self) -> Kevent {
        Kevent {
            ident: self.ident as usize,
            filter: self.filter,
            flags: self.flags,
            fflags: self.fflags,
            data: self.data as isize,
            udata: self.udata as usize,
        }
    }
    fn extensions(self) -> Option<[u64; 2]> {
        Some(self.ext)
    }
    fn from_event(event: Kevent, ext: Option<[u64; 2]>) -> Self {
        Self {
            ident: event.ident as u64,
            filter: event.filter,
            flags: event.flags,
            fflags: event.fflags,
            data: event.data as i64,
            udata: event.udata as u64,
            ext: ext.unwrap_or_default(),
        }
    }
}

/// # Safety
/// Event arrays and the optional timeout are valid for their stated lengths.
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn kevent64(
    queue: c_int,
    changes: *const Kevent64,
    nchanges: c_int,
    events: *mut Kevent64,
    nevents: c_int,
    flags: u32,
    timeout: *const libc::timespec,
) -> c_int {
    if flags & KEVENT_ID_FLAGS != 0 {
        crate::errno::set(libc::EINVAL);
        return -1;
    }
    if flags & KEVENT_FLAG_WORKQ != 0 {
        // FIXME (ACCURACY): the kernel-managed workqueue kqueue is not modeled.
        crate::errno::set(libc::ENOTSUP);
        return -1;
    }
    // SAFETY: forwards the caller's arrays through the native 48-byte codec.
    unsafe { kevent_inner(queue, changes, nchanges, events, nevents, flags, timeout) }
}

/// The Mach filter returns status and sizes through the event, not the buffer.
fn receive_mach_event(
    registration: Registration,
    member: Name,
) -> Option<(Kevent, Option<[u64; 2]>)> {
    let mut event = registration.fired();
    let Some(mut ext) = registration
        .ext
        .filter(|_| registration.fflags & MACH_RCV_MSG != 0)
    else {
        event.data = member as isize;
        return Some((event, registration.ext));
    };
    let size = ext[1] as u32;
    let large = registration.fflags & MACH_RCV_LARGE != 0 || size == 0;
    // SAFETY: the guest registered a buffer alive until the filter delivers.
    let received = unsafe {
        crate::mach::msg::receive_result(ext[0] as *mut u8, size, member, 0, large, true)
    };
    if received.status == crate::mach::kern::MACH_RCV_TIMED_OUT {
        return None;
    }
    event.fflags = received.status as u32;
    event.data = if received.status == crate::mach::kern::MACH_RCV_TOO_LARGE
        && (registration.fflags & MACH_RCV_LARGE_IDENTITY != 0 || size == 0)
    {
        received.port as isize
    } else {
        0
    };
    ext[1] = u64::from(received.message_size) + u64::from(received.trailer_size);
    Some((event, Some(ext)))
}

pub(super) fn mach_event<E: Event>(registration: Registration, member: Name) -> Option<E> {
    receive_mach_event(registration, member).map(|(event, ext)| E::from_event(event, ext))
}

pub(super) fn validate_mach_change(change: &Kevent) -> Result<(), c_int> {
    let unsupported =
        MACH_MSG_STRICT_REPLY | MACH_RCV_VOUCHER | MACH_RCV_SYNC_PEEK | MACH_RCV_TRAILER_MASK;
    if change.fflags & unsupported != 0 {
        // FIXME (ACCURACY): these receive policies require richer Mach results.
        return Err(crate::errno::from_host(libc::ENOTSUP));
    }
    Ok(())
}

pub(super) unsafe fn write_events<E: Event>(events: *mut E, out: &[E]) {
    for (index, event) in out.iter().enumerate() {
        // SAFETY: caller's output capacity covers `out`; legacy records may be unaligned.
        unsafe { events.add(index).write_unaligned(*event) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mach::{kern::*, msg, space};

    struct QueueFd(c_int);
    impl QueueFd {
        fn new() -> Self {
            let fd = kqueue();
            assert!(fd >= 0);
            Self(fd)
        }
    }
    impl Drop for QueueFd {
        fn drop(&mut self) {
            unsafe { crate::net::descriptor::close(self.0) };
        }
    }

    fn receive_port() -> Name {
        let mut port = 0;
        assert_eq!(
            unsafe { space::mach_port_allocate(space::TASK_SELF, space::RIGHT_RECEIVE, &mut port) },
            KERN_SUCCESS
        );
        assert_eq!(
            space::mach_port_insert_right(space::TASK_SELF, port, port, msg::MAKE_SEND),
            KERN_SUCCESS
        );
        port
    }

    fn send(port: Name, id: u32, payload: &[u8]) {
        let mut bytes = vec![0u8; 24 + payload.len()];
        for (offset, value) in [
            (0, msg::COPY_SEND),
            (4, bytes.len() as u32),
            (8, port),
            (20, id),
        ] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes[24..].copy_from_slice(payload);
        assert_eq!(
            unsafe { msg::mach_msg(bytes.as_mut_ptr().cast(), 1, bytes.len() as u32, 0, 0, 0, 0) },
            MACH_MSG_SUCCESS
        );
    }

    fn register(queue: c_int, port: Name, buffer: &mut [u8], options: u32) -> Kevent64 {
        let change = Kevent64 {
            ident: u64::from(port),
            filter: EVFILT_MACHPORT,
            flags: EV_ADD,
            fflags: options,
            udata: 0x0123_4567_89ab_cdef,
            ext: [buffer.as_mut_ptr() as u64, buffer.len() as u64],
            ..Kevent64::default()
        };
        assert_eq!(
            unsafe {
                kevent64(
                    queue,
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    0,
                    std::ptr::null(),
                )
            },
            0
        );
        change
    }

    fn poll(queue: c_int, event: &mut Kevent64) -> c_int {
        unsafe {
            kevent64(
                queue,
                std::ptr::null(),
                0,
                event,
                1,
                KEVENT_FLAG_IMMEDIATE,
                std::ptr::null(),
            )
        }
    }

    #[test]
    fn native_layout_receipts_and_error_only_collection_preserve_ready_events() {
        assert_eq!(size_of::<Kevent64>(), 48);
        assert_eq!(align_of::<Kevent64>(), 8);
        assert_eq!(std::mem::offset_of!(Kevent64, ext), 32);
        let queue = QueueFd::new();
        let change = Kevent64 {
            ident: 42,
            filter: EVFILT_USER,
            flags: EV_ADD | EV_RECEIPT,
            data: -7,
            udata: 0xfedc_ba98_7654_3210,
            ext: [11, 22],
            ..Kevent64::default()
        };
        let mut got = Kevent64::default();
        assert_eq!(
            unsafe {
                kevent64(
                    queue.0,
                    &change,
                    1,
                    &mut got,
                    1,
                    KEVENT_FLAG_ERROR_EVENTS,
                    std::ptr::null(),
                )
            },
            1
        );
        assert_eq!(got.flags, EV_ADD | EV_RECEIPT | EV_ERROR);
        assert_eq!(got.data, 0);
        assert_eq!(got.udata, change.udata);
        assert_eq!(got.ext, [11, 22]);
        let trigger = Kevent64 {
            flags: 0,
            fflags: NOTE_TRIGGER,
            ..change
        };
        assert_eq!(
            unsafe {
                kevent64(
                    queue.0,
                    &trigger,
                    1,
                    &mut got,
                    1,
                    KEVENT_FLAG_ERROR_EVENTS,
                    std::ptr::null(),
                )
            },
            0
        );
        assert_eq!(poll(queue.0, &mut got), 1);
        assert_eq!(got.ident, 42);
        assert_eq!(got.udata, change.udata);
        assert_eq!(got.ext, [11, 22]);
    }

    #[test]
    fn legacy_and_extended_calls_cannot_share_a_queue() {
        let queue = QueueFd::new();
        assert_eq!(
            unsafe {
                kevent(
                    queue.0,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                kevent64(
                    queue.0,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    0,
                    std::ptr::null(),
                )
            },
            -1
        );
        assert_eq!(crate::errno::get(), libc::EINVAL);
        let queue = QueueFd::new();
        assert_eq!(
            unsafe {
                kevent64(
                    queue.0,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    0,
                    std::ptr::null(),
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                kevent(
                    queue.0,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            },
            -1
        );
        assert_eq!(crate::errno::get(), libc::EINVAL);
    }

    #[test]
    fn a_mach_event_receives_the_message_and_reports_native_metadata() {
        let queue = QueueFd::new();
        let port = receive_port();
        let mut buffer = [0xcc; 32];
        let change = register(queue.0, port, &mut buffer, MACH_RCV_MSG);
        send(port, 1234, &[]);
        let mut got = Kevent64::default();
        assert_eq!(poll(queue.0, &mut got), 1);
        assert_eq!(got.ident, u64::from(port));
        assert_eq!(got.udata, change.udata);
        assert_eq!(got.fflags, MACH_MSG_SUCCESS as u32);
        assert_eq!(got.data, 0);
        assert_eq!(got.ext, [change.ext[0], 32]);
        assert_eq!(u32::from_le_bytes(buffer[4..8].try_into().unwrap()), 24);
        assert_eq!(
            (u32::from_le_bytes(buffer[0..4].try_into().unwrap()) >> 8) & 0x1f,
            msg::MOVE_SEND
        );
        assert_eq!(u32::from_le_bytes(buffer[20..24].try_into().unwrap()), 1234);
        assert_eq!(&buffer[24..32], &[0, 0, 0, 0, 8, 0, 0, 0]);
        assert_eq!(poll(queue.0, &mut got), 0);
        space::destroy(port);
    }

    #[test]
    fn a_large_receive_reports_size_without_overwriting_the_buffer_then_retries() {
        let queue = QueueFd::new();
        let port = receive_port();
        let mut buffer = [0xa5; 32];
        let mut change = register(
            queue.0,
            port,
            &mut buffer,
            MACH_RCV_MSG | MACH_RCV_LARGE | MACH_RCV_LARGE_IDENTITY,
        );
        let payload = [42u8; 16];
        send(port, 5678, &payload);
        let mut got = Kevent64::default();
        assert_eq!(poll(queue.0, &mut got), 1);
        assert_eq!(got.fflags, MACH_RCV_TOO_LARGE as u32);
        assert_eq!(got.data, i64::from(port));
        assert_eq!(got.ext[1], 40);
        assert_eq!(buffer, [0xa5; 32]);
        let mut larger = [0u8; 64];
        change.flags = EV_ENABLE;
        change.ext = [larger.as_mut_ptr() as u64, larger.len() as u64];
        assert_eq!(
            unsafe {
                kevent64(
                    queue.0,
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    0,
                    std::ptr::null(),
                )
            },
            0
        );
        assert_eq!(poll(queue.0, &mut got), 1);
        assert_eq!(got.fflags, MACH_MSG_SUCCESS as u32);
        assert_eq!(got.data, 0);
        assert_eq!(got.ext[1], 48);
        assert_eq!(&larger[24..40], &payload);
        assert_eq!(poll(queue.0, &mut got), 0);
        space::destroy(port);
    }

    #[test]
    fn a_destructive_too_small_receive_copies_the_minimal_header_and_trailer() {
        let queue = QueueFd::new();
        let port = receive_port();
        let mut buffer = [0xa5; 32];
        register(queue.0, port, &mut buffer, MACH_RCV_MSG);
        send(port, 7777, &[42; 16]);
        let mut got = Kevent64::default();
        assert_eq!(poll(queue.0, &mut got), 1);
        assert_eq!(got.fflags, MACH_RCV_TOO_LARGE as u32);
        assert_eq!(got.data, 0);
        assert_eq!(got.ext[1], 32);
        assert_eq!(u32::from_le_bytes(buffer[4..8].try_into().unwrap()), 24);
        assert_eq!(u32::from_le_bytes(buffer[20..24].try_into().unwrap()), 7777);
        assert_eq!(&buffer[24..32], &[0, 0, 0, 0, 8, 0, 0, 0]);
        assert_eq!(poll(queue.0, &mut got), 0);
        space::destroy(port);
    }

    #[test]
    fn an_unusable_linear_buffer_reports_invalid_data_and_consumes_the_message() {
        let queue = QueueFd::new();
        let port = receive_port();
        let mut buffer = [0xa5; 16];
        let mut change = register(queue.0, port, &mut buffer, MACH_RCV_MSG);
        send(port, 10, &[]);
        let mut got = Kevent64::default();
        assert_eq!(poll(queue.0, &mut got), 1);
        assert_eq!(got.fflags, MACH_RCV_INVALID_DATA as u32);
        assert_eq!(got.ext[1], 0);
        assert_eq!(buffer, [0xa5; 16]);
        change.ext = [0, 32];
        change.flags = EV_ENABLE;
        assert_eq!(
            unsafe {
                kevent64(
                    queue.0,
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    0,
                    std::ptr::null(),
                )
            },
            0
        );
        send(port, 11, &[]);
        assert_eq!(poll(queue.0, &mut got), 1);
        assert_eq!(got.fflags, MACH_RCV_INVALID_DATA as u32);
        assert_eq!(got.ext[1], 0);
        assert_eq!(poll(queue.0, &mut got), 0);
        space::destroy(port);
    }
}
