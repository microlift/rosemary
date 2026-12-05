//! `CFMessagePort`: named ports for request/reply messages between processes.
//!
//! A local port checks its name in with the bootstrap server and a remote one
//! looks it up there, so the two ends meet through `darwin`'s Mach. Both ends
//! are always this implementation, so the message layout is this file's own:
//! a header whose `msgh_id` is the caller's message id, then the data's length
//! and bytes.

use std::collections::VecDeque;
use std::ffi::{CString, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use darwin::mach::bootstrap;
use darwin::mach::kern::{
    BOOTSTRAP_SUCCESS, KERN_SUCCESS, MACH_MSG_SUCCESS, MACH_RCV_TIMED_OUT, MACH_RCV_TOO_LARGE,
    MACH_SEND_INVALID_DEST, MACH_SEND_TIMED_OUT,
};
use darwin::mach::msg::{self, BITS_LOCAL_SHIFT, BITS_PORTS_MASK};
use darwin::mach::space::{self, MACH_PORT_NULL, Name};

use crate::base::{CFIndex, CFTypeRef};
use crate::runloop::Source;

/// `CFDataRef (*CFMessagePortCallBack)(CFMessagePortRef local, SInt32 msgid,
/// CFDataRef data, void *info)`
pub type Callout = unsafe extern "C" fn(CFTypeRef, i32, CFTypeRef, *mut c_void) -> CFTypeRef;

#[repr(C)]
pub struct Context {
    pub version: CFIndex,
    pub info: *mut c_void,
    pub retain: *const c_void,
    pub release: *const c_void,
    pub copy_description: *const c_void,
}

/// `kCFMessagePort*` results of `CFMessagePortSendRequest`.
mod status {
    pub const SUCCESS: i32 = 0;
    pub const SEND_TIMEOUT: i32 = -1;
    pub const RECEIVE_TIMEOUT: i32 = -2;
    pub const IS_INVALID: i32 = -3;
    pub const TRANSPORT_ERROR: i32 = -4;
    pub const BECAME_INVALID: i32 = -5;
}

/// `mach_msg_header_t`, then this file's length word.
const HEADER: usize = 24;
const LENGTH_AT: usize = HEADER;
const DATA_AT: usize = LENGTH_AT + 4;
/// The length word of a reply whose callout returned no data at all, which
/// the requester sees as a null `returnData` rather than an empty one.
const NO_DATA: u32 = u32::MAX;
/// `MAX_TRAILER_SIZE`: room a receive buffer leaves after the message.
const MAX_TRAILER: usize = 68;
/// What a receive first offers; `MACH_RCV_LARGE` says when it was too little.
const FIRST_RECEIVE: usize = 4096;

/// A request taken off a local port, waiting for its run loop.
struct Request {
    id: i32,
    data: Vec<u8>,
    /// A send-once right for the reply, or null when none is wanted.
    reply: Name,
}

struct Port {
    name: Option<String>,
    /// A receive right for a local port, a send right for a remote one.
    mach: Name,
    remote: bool,
    callout: Option<Callout>,
    info: usize,
    valid: AtomicBool,
    inbox: Mutex<VecDeque<Request>>,
    source: Mutex<Option<Weak<Source>>>,
}

// SAFETY: `info` and the callout are opaque values handed back to the guest,
// never dereferenced here.
unsafe impl Send for Port {}
unsafe impl Sync for Port {}

unsafe fn borrow(port: CFTypeRef) -> Option<std::mem::ManuallyDrop<Arc<Port>>> {
    if port.is_null() || !crate::runloop::is_noted::<Port>(port as usize) {
        return None;
    }
    // SAFETY: a handle `publish` made, which is a leaked `Arc<Port>`.
    Some(std::mem::ManuallyDrop::new(unsafe {
        Arc::from_raw(port.cast::<Port>())
    }))
}

fn publish(port: Port) -> CFTypeRef {
    let handle = Arc::into_raw(Arc::new(port));
    crate::runloop::note(handle);
    handle.cast()
}

/// The text of a `CFStringRef` name, or `None` for anything else.
unsafe fn name_of(name: CFTypeRef) -> Option<CString> {
    // SAFETY: the caller's string or null.
    let string = unsafe { crate::string::as_string(name) }?;
    CString::new(string.utf8()).ok()
}

/// `CFMessagePortRef CFMessagePortCreateLocal(CFAllocatorRef, CFStringRef name,
/// CFMessagePortCallBack, CFMessagePortContext *, Boolean *shouldFreeInfo)`
///
/// FIXME (ACCURACY): the context's retain and release callbacks are not
/// called, as for every other context here.
///
/// # Safety
///
/// `context` is null or a live context and `should_free` null or writable.
pub unsafe extern "C" fn create_local(
    _allocator: CFTypeRef,
    name: CFTypeRef,
    callout: Option<Callout>,
    context: *const Context,
    should_free: *mut u8,
) -> CFTypeRef {
    // Apple's answer whenever no port is made: the caller still owns `info`.
    if !should_free.is_null() {
        // SAFETY: the caller states it is writable.
        unsafe { *should_free = 1 };
    }
    let info = match context.is_null() {
        true => 0,
        // SAFETY: the caller states it is a live context.
        false => (unsafe { (*context).info }) as usize,
    };
    let mut mach = MACH_PORT_NULL;
    let text = match name.is_null() {
        // An unnamed port is reachable only through a send right made from it.
        true => {
            // SAFETY: a local for the out-parameter.
            let rc = unsafe {
                space::mach_port_allocate(space::TASK_SELF, space::RIGHT_RECEIVE, &mut mach)
            };
            if rc != KERN_SUCCESS {
                return std::ptr::null();
            }
            None
        }
        false => {
            // SAFETY: the caller's string.
            let Some(text) = (unsafe { name_of(name) }) else {
                return std::ptr::null();
            };
            // SAFETY: a C string and a local for the out-parameter.
            let rc = unsafe {
                bootstrap::bootstrap_check_in(space::BOOTSTRAP, text.as_ptr(), &mut mach)
            };
            if rc != BOOTSTRAP_SUCCESS {
                return std::ptr::null();
            }
            Some(text.into_string().unwrap_or_default())
        }
    };
    if !should_free.is_null() {
        unsafe { *should_free = 0 };
    }
    publish(Port {
        name: text,
        mach,
        remote: false,
        callout,
        info,
        valid: AtomicBool::new(true),
        inbox: Mutex::new(VecDeque::new()),
        source: Mutex::new(None),
    })
}

/// `CFMessagePortRef CFMessagePortCreateRemote(CFAllocatorRef, CFStringRef)`
///
/// Null when nothing has checked the name in, which is how a program learns
/// that no other instance of it is running.
pub unsafe extern "C" fn create_remote(_allocator: CFTypeRef, name: CFTypeRef) -> CFTypeRef {
    // SAFETY: the caller's string.
    let Some(text) = (unsafe { name_of(name) }) else {
        return std::ptr::null();
    };
    let mut mach = MACH_PORT_NULL;
    // SAFETY: a C string and a local for the out-parameter.
    if unsafe { bootstrap::bootstrap_look_up(space::BOOTSTRAP, text.as_ptr(), &mut mach) }
        != BOOTSTRAP_SUCCESS
    {
        return std::ptr::null();
    }
    publish(Port {
        name: Some(text.into_string().unwrap_or_default()),
        mach,
        remote: true,
        callout: None,
        info: 0,
        valid: AtomicBool::new(true),
        inbox: Mutex::new(VecDeque::new()),
        source: Mutex::new(None),
    })
}

pub unsafe extern "C" fn is_valid(port: CFTypeRef) -> u8 {
    unsafe { borrow(port) }.is_some_and(|p| p.valid.load(Ordering::Acquire)) as u8
}

pub unsafe extern "C" fn is_remote(port: CFTypeRef) -> u8 {
    unsafe { borrow(port) }.is_some_and(|p| p.remote) as u8
}

/// `CFStringRef CFMessagePortGetName(CFMessagePortRef)`, which the port owns.
pub unsafe extern "C" fn get_name(port: CFTypeRef) -> CFTypeRef {
    let Some(port) = (unsafe { borrow(port) }) else {
        return std::ptr::null();
    };
    port.name
        .as_deref()
        .map_or(std::ptr::null(), crate::string::immortal)
}

/// `void CFMessagePortInvalidate(CFMessagePortRef)`
pub unsafe extern "C" fn invalidate(port: CFTypeRef) {
    let Some(port) = (unsafe { borrow(port) }) else {
        return;
    };
    if !port.valid.swap(false, Ordering::AcqRel) {
        return;
    }
    if let Some(source) = port.source().as_ref() {
        source.invalidate();
    }
    match port.remote {
        true => {
            space::mach_port_deallocate(space::TASK_SELF, port.mach);
        }
        // A listener owns the receive right once it is running, and gives it
        // up when this message tells it the port is no longer valid.
        false if port.listening() => {
            let _ = send(
                port.mach,
                msg::MAKE_SEND,
                0,
                Some(&[]),
                MACH_PORT_NULL,
                None,
            );
        }
        false => {
            space::destroy(port.mach);
        }
    }
    for request in port
        .inbox
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
    {
        if request.reply != MACH_PORT_NULL {
            space::mach_port_deallocate(space::TASK_SELF, request.reply);
        }
    }
}

impl Port {
    fn source(&self) -> Option<Arc<Source>> {
        self.source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(Weak::upgrade)
    }

    fn listening(&self) -> bool {
        self.source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

/// `CFRunLoopSourceRef CFMessagePortCreateRunLoopSource(CFAllocatorRef,
/// CFMessagePortRef local, CFIndex order)`
///
/// Requests are taken off the port by a thread of their own and answered on
/// whichever loop the source is in, as Apple's version-1 source would.
pub unsafe extern "C" fn create_run_loop_source(
    _allocator: CFTypeRef,
    port: CFTypeRef,
    _order: CFIndex,
) -> CFTypeRef {
    let Some(port) = (unsafe { borrow(port) }) else {
        return std::ptr::null();
    };
    if port.remote || !port.valid.load(Ordering::Acquire) {
        return std::ptr::null();
    }
    let mut slot = port.source.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(source) = slot.as_ref().and_then(Weak::upgrade) {
        return Arc::into_raw(source).cast();
    }
    let first = slot.is_none();
    let source = crate::runloop::new_source(Some(perform), Arc::as_ptr(&port) as usize);
    *slot = Some(Arc::downgrade(&source));
    drop(slot);
    if first {
        let port = Arc::clone(&port);
        std::thread::Builder::new()
            .name("CFMessagePort".into())
            .spawn(move || listen(&port))
            .ok();
    }
    Arc::into_raw(source).cast()
}

/// Take requests off a local port until it is invalidated.
fn listen(port: &Port) {
    loop {
        let Ok(message) = receive(port.mach, None) else {
            break;
        };
        if !port.valid.load(Ordering::Acquire) {
            break;
        }
        port.inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(Request {
                id: message.id,
                data: message.data.unwrap_or_default(),
                reply: message.reply,
            });
        if let Some(source) = port.source() {
            source.deliver();
        }
    }
    space::destroy(port.mach);
}

/// Answer every request waiting on the port.
unsafe extern "C" fn perform(info: *mut c_void) {
    let Some(port) = (unsafe { borrow(info) }) else {
        return;
    };
    loop {
        let next = port
            .inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        let Some(request) = next else {
            break;
        };
        let data = crate::collections::new_data(request.data);
        let answer = match port.callout {
            // SAFETY: the creator's callout, with its own port and info.
            Some(callout) => unsafe { callout(info, request.id, data, port.info as *mut c_void) },
            None => std::ptr::null(),
        };
        // SAFETY: the data this call made.
        unsafe { crate::api::CFRelease(data) };
        if request.reply != MACH_PORT_NULL {
            // SAFETY: a CFData or null.
            let bytes = unsafe { crate::collections::data(answer) }.map(|d| d.clone());
            let _ = send(
                request.reply,
                msg::MOVE_SEND_ONCE,
                request.id,
                bytes.as_deref(),
                MACH_PORT_NULL,
                None,
            );
        }
        // The port releases what its callout returned.
        if !answer.is_null() {
            unsafe { crate::api::CFRelease(answer) };
        }
    }
}

/// `SInt32 CFMessagePortSendRequest(CFMessagePortRef remote, SInt32 msgid,
/// CFDataRef data, CFTimeInterval sendTimeout, CFTimeInterval rcvTimeout,
/// CFStringRef replyMode, CFDataRef *returnData)`
///
/// FIXME (ACCURACY): waiting for the reply blocks the thread rather than
/// running its loop in `replyMode`, so nothing else in that mode is serviced
/// meanwhile.
///
/// # Safety
///
/// `data` is null or a CFData and `return_data` null or writable.
pub unsafe extern "C" fn send_request(
    port: CFTypeRef,
    id: i32,
    data: CFTypeRef,
    send_timeout: f64,
    receive_timeout: f64,
    reply_mode: CFTypeRef,
    return_data: *mut CFTypeRef,
) -> i32 {
    let Some(port) = (unsafe { borrow(port) }) else {
        return status::IS_INVALID;
    };
    if !port.remote || !port.valid.load(Ordering::Acquire) {
        return status::IS_INVALID;
    }
    // SAFETY: a CFData or null.
    let bytes = unsafe { crate::collections::data(data) }.map_or_else(Vec::new, |d| d.clone());
    let wants_reply = !reply_mode.is_null() && !return_data.is_null();
    let mut reply = MACH_PORT_NULL;
    if wants_reply {
        // SAFETY: a local for the out-parameter.
        let rc = unsafe {
            space::mach_port_allocate(space::TASK_SELF, space::RIGHT_RECEIVE, &mut reply)
        };
        if rc != KERN_SUCCESS {
            return status::TRANSPORT_ERROR;
        }
    }
    let sent = send(
        port.mach,
        msg::COPY_SEND,
        id,
        Some(&bytes),
        reply,
        timeout_ms(send_timeout),
    );
    let status = match sent {
        MACH_MSG_SUCCESS => status::SUCCESS,
        MACH_SEND_TIMED_OUT => status::SEND_TIMEOUT,
        MACH_SEND_INVALID_DEST => {
            // SAFETY: the port this call borrowed.
            unsafe { invalidate(Arc::as_ptr(&port).cast()) };
            status::BECAME_INVALID
        }
        _ => status::TRANSPORT_ERROR,
    };
    if status != status::SUCCESS || !wants_reply {
        if reply != MACH_PORT_NULL {
            space::destroy(reply);
        }
        return status;
    }
    let answer = receive(reply, timeout_ms(receive_timeout));
    space::destroy(reply);
    match answer {
        Ok(message) => {
            let object = message
                .data
                .map_or(std::ptr::null(), crate::collections::new_data);
            // SAFETY: the caller states it is writable.
            unsafe { *return_data = object };
            status::SUCCESS
        }
        Err(MACH_RCV_TIMED_OUT) => status::RECEIVE_TIMEOUT,
        Err(_) => status::TRANSPORT_ERROR,
    }
}

/// A `CFTimeInterval` as a `mach_msg` timeout in milliseconds.
fn timeout_ms(seconds: f64) -> Option<u32> {
    (seconds.is_finite() && seconds >= 0.0).then(|| (seconds * 1000.0).min(u32::MAX as f64) as u32)
}

/// Send `payload` to `destination`, carrying a send-once right for `reply`
/// when it is not null; a `None` payload is a reply without data.
fn send(
    destination: Name,
    disposition: u32,
    id: i32,
    payload: Option<&[u8]>,
    reply: Name,
    timeout: Option<u32>,
) -> i32 {
    let data = payload.unwrap_or_default();
    let size = (DATA_AT + data.len()).next_multiple_of(4);
    let Ok(size32) = u32::try_from(size) else {
        return darwin::mach::kern::MACH_SEND_TOO_LARGE;
    };
    let mut buffer = vec![0u8; size];
    let local = match reply {
        MACH_PORT_NULL => 0,
        _ => msg::MAKE_SEND_ONCE,
    };
    let bits = disposition | (local << BITS_LOCAL_SHIFT);
    let length = payload.map_or(NO_DATA, |data| data.len() as u32);
    buffer[0..4].copy_from_slice(&bits.to_ne_bytes());
    buffer[4..8].copy_from_slice(&size32.to_ne_bytes());
    buffer[8..12].copy_from_slice(&destination.to_ne_bytes());
    buffer[12..16].copy_from_slice(&reply.to_ne_bytes());
    buffer[20..24].copy_from_slice(&id.to_ne_bytes());
    buffer[LENGTH_AT..DATA_AT].copy_from_slice(&length.to_ne_bytes());
    buffer[DATA_AT..DATA_AT + data.len()].copy_from_slice(data);
    let option = match timeout {
        Some(_) => msg::SEND_MSG | msg::SEND_TIMEOUT,
        None => msg::SEND_MSG,
    };
    // SAFETY: a whole message of the size given.
    unsafe {
        msg::mach_msg(
            buffer.as_mut_ptr().cast(),
            option,
            size32,
            0,
            MACH_PORT_NULL,
            timeout.unwrap_or(0),
            MACH_PORT_NULL,
        )
    }
}

struct Received {
    id: i32,
    /// `None` for a reply that carried no data.
    data: Option<Vec<u8>>,
    /// The send-once right the sender attached, or null.
    reply: Name,
}

/// Wait for a message on `port`, for `timeout` milliseconds or forever.
fn receive(port: Name, timeout: Option<u32>) -> Result<Received, i32> {
    let mut capacity = FIRST_RECEIVE;
    loop {
        let mut buffer = vec![0u8; capacity + MAX_TRAILER];
        let option = match timeout {
            Some(_) => msg::RCV_MSG | msg::RCV_LARGE | msg::RCV_TIMEOUT,
            None => msg::RCV_MSG | msg::RCV_LARGE,
        };
        // SAFETY: a writable buffer of the size given.
        let rc = unsafe {
            msg::mach_msg(
                buffer.as_mut_ptr().cast(),
                option,
                0,
                buffer.len() as u32,
                port,
                timeout.unwrap_or(0),
                MACH_PORT_NULL,
            )
        };
        let word = |at: usize| u32::from_ne_bytes(buffer[at..at + 4].try_into().unwrap());
        if rc == MACH_RCV_TOO_LARGE {
            capacity = word(4) as usize;
            continue;
        }
        if rc != MACH_MSG_SUCCESS {
            return Err(rc);
        }
        let size = word(4) as usize;
        let remote_bits = word(0) & BITS_PORTS_MASK;
        let reply = match remote_bits {
            0 => MACH_PORT_NULL,
            _ => word(8),
        };
        let id = word(20) as i32;
        let data = match size >= DATA_AT {
            true => match word(LENGTH_AT) {
                NO_DATA => None,
                length => {
                    let end = (DATA_AT + length as usize).min(size);
                    Some(buffer[DATA_AT..end].to_vec())
                }
            },
            false => Some(Vec::new()),
        };
        return Ok(Received { id, data, reply });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicI32;

    fn cf_string(text: &str) -> CFTypeRef {
        crate::string::from_bytes(text.as_bytes(), false)
    }

    #[test]
    fn a_remote_port_for_an_unregistered_name_is_null() {
        crate::bootstrap();
        let name = cf_string("org.rosemary.test.messageport.nobody");
        assert!(unsafe { create_remote(std::ptr::null(), name) }.is_null());
    }

    #[test]
    fn a_request_is_answered_by_the_local_ports_callout() {
        crate::bootstrap();
        static SEEN: AtomicI32 = AtomicI32::new(0);
        unsafe extern "C" fn callout(
            _port: CFTypeRef,
            id: i32,
            data: CFTypeRef,
            _info: *mut c_void,
        ) -> CFTypeRef {
            SEEN.store(id, Ordering::SeqCst);
            let mut bytes = unsafe { crate::collections::data(data) }.unwrap().clone();
            bytes.reverse();
            crate::collections::new_data(bytes)
        }
        let name = cf_string("org.rosemary.test.messageport.echo");
        let local = unsafe {
            create_local(
                std::ptr::null(),
                name,
                Some(callout),
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        };
        assert!(!local.is_null());
        // A second local port cannot take a name already checked in.
        let again = unsafe {
            create_local(
                std::ptr::null(),
                name,
                Some(callout),
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        };
        assert!(again.is_null());

        let source = unsafe { create_run_loop_source(std::ptr::null(), local, 0) };
        let source = unsafe { std::mem::ManuallyDrop::new(Arc::from_raw(source.cast::<Source>())) };
        let server = std::thread::spawn({
            let source = Arc::clone(&source);
            move || {
                let run_loop = crate::runloop::current();
                run_loop.add_source(&source, crate::runloop::DEFAULT_MODE);
                run_loop.run_in_mode(crate::runloop::DEFAULT_MODE, 10.0, true)
            }
        });

        let remote = unsafe { create_remote(std::ptr::null(), name) };
        assert!(!remote.is_null());
        assert_eq!(unsafe { is_remote(remote) }, 1);
        let request = crate::collections::new_data(b"abc".to_vec());
        let mut answer: CFTypeRef = std::ptr::null();
        let mode = cf_string("reply");
        let rc = unsafe { send_request(remote, 42, request, 5.0, 5.0, mode, &mut answer) };
        assert_eq!(rc, status::SUCCESS);
        assert_eq!(SEEN.load(Ordering::SeqCst), 42);
        assert_eq!(
            unsafe { crate::collections::data(answer) }
                .unwrap()
                .as_slice(),
            b"cba"
        );
        assert_eq!(
            server.join().unwrap(),
            crate::runloop::result::HANDLED_SOURCE
        );

        unsafe { invalidate(local) };
        assert_eq!(unsafe { is_valid(local) }, 0);
        assert!(!source.is_valid());
    }
}
