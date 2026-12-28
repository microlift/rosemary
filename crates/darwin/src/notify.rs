//! `<notify.h>`: named events with no contents, and a 64-bit state per name.
//! `notifyd` carries them between the processes of a Mac; here they travel
//! between the guests of one prefix the way [`crate::distnote`] carries
//! distributed notifications.
//!
//! FIXME (ACCURACY): the events macOS itself posts - a changed time zone, a
//! changed network - come from daemons no prefix runs, so nobody posts them.

use std::ffi::{CStr, c_char, c_int};
use std::sync::Mutex;

use libc::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use crate::dispatch::{block, object, queue};
use crate::distnote::Channel;
use crate::mach::{msg, space, wire};

const STATUS_OK: u32 = 0;
const STATUS_INVALID_NAME: u32 = 1;
const STATUS_INVALID_TOKEN: u32 = 2;
const STATUS_INVALID_PORT: u32 = 3;
const STATUS_INVALID_FILE: u32 = 4;
const STATUS_INVALID_SIGNAL: u32 = 5;
const STATUS_INVALID_REQUEST: u32 = 6;
const STATUS_FAILED: u32 = 1_000_000;

/// `NOTIFY_REUSE`: post to the port or descriptor the caller already has.
const REUSE: c_int = 1;

static CHANNEL: Channel = Channel::new("notify");

/// How a registration hears of a post.
enum Delivery {
    /// `notify_check` asks. Set at first, as Darwin's first check says yes.
    Check {
        posted: bool,
    },
    /// Only `notify_get_state` and `notify_set_state` use the token.
    Plain,
    /// A copied `notify_handler_t` and the retained queue it runs on.
    Block {
        block: u64,
        queue: u64,
    },
    /// The token, big-endian, is written to this descriptor.
    Descriptor(OwnedFd),
    /// An empty message with the token as its id.
    Port(wire::Address),
    Signal(c_int),
    /// This runtime's own, called on the channel's thread.
    Native(fn(&str)),
}

struct Registration {
    token: c_int,
    name: String,
    delivery: Delivery,
}

struct Table {
    next: c_int,
    registrations: Vec<Registration>,
}

static TABLE: Mutex<Table> = Mutex::new(Table {
    next: 1,
    registrations: Vec::new(),
});

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A handler on its way to its queue, holding its own reference to the block.
struct Call {
    block: u64,
    token: c_int,
}

unsafe extern "C" fn run(context: *mut std::ffi::c_void) {
    // SAFETY: the box `deliver` made for this one call.
    let call = unsafe { Box::from_raw(context.cast::<Call>()) };
    // SAFETY: a `void (^)(int)` copied when it was registered; a cancelled
    // registration's last calls still find it alive.
    unsafe { block::invoke_with(call.block, call.token as u64) };
    block::release(call.block);
}

/// Tell every registration of this process for `name`.
fn deliver(name: &str) {
    let mut natives = Vec::new();
    for registration in &mut table().registrations {
        if registration.name != name {
            continue;
        }
        let token = registration.token;
        match &mut registration.delivery {
            Delivery::Check { posted } => *posted = true,
            Delivery::Plain => {}
            Delivery::Block { block, queue } => {
                let Some(block) = block::copy(*block) else {
                    continue;
                };
                let context = Box::into_raw(Box::new(Call { block, token })) as u64;
                // SAFETY: a queue the registration retains, and a box `run`
                // consumes exactly once.
                unsafe { queue::async_f(*queue, context, run as *const () as usize as u64) };
            }
            Delivery::Descriptor(fd) => {
                let bytes = token.to_be_bytes();
                // SAFETY: four bytes of a live local. A full pipe drops it.
                unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
            }
            Delivery::Port(address) => msg::deliver_empty(*address, token),
            // SAFETY: a signal number checked when it was registered.
            Delivery::Signal(signal) => unsafe {
                libc::kill(libc::getpid(), *signal);
            },
            Delivery::Native(callback) => natives.push(*callback),
        }
    }
    // Outside the lock, which a callback may want.
    for callback in natives {
        callback(name);
    }
}

fn arrived(message: Vec<u8>) {
    if let Ok(name) = std::str::from_utf8(&message) {
        deliver(name);
    }
}

fn register(name: String, delivery: Delivery) -> c_int {
    // With nowhere to listen, this process's own posts still arrive.
    CHANNEL.listen(arrived);
    let mut table = table();
    let token = table.next;
    table.next += 1;
    table.registrations.push(Registration {
        token,
        name,
        delivery,
    });
    token
}

/// Call `callback` with `name` each time it is posted in this prefix.
pub fn subscribe(name: &str, callback: fn(&str)) {
    register(name.to_owned(), Delivery::Native(callback));
}

/// Post `name` to every process of the prefix, this one included.
pub fn post(name: &str) {
    if !CHANNEL.post(name.as_bytes()) {
        deliver(name);
    }
}

/// # Safety
///
/// `name` is null or a NUL-terminated string.
unsafe fn name_of(name: *const c_char) -> Option<String> {
    if name.is_null() {
        return None;
    }
    // SAFETY: the caller's string.
    let name = unsafe { CStr::from_ptr(name) }.to_str().ok()?;
    (!name.is_empty()).then(|| name.to_owned())
}

/// Register for `name` and give the caller its token.
///
/// # Safety
///
/// `name` is null or a NUL-terminated string, and `out` null or writable.
unsafe fn register_for(
    name: *const c_char,
    out: *mut c_int,
    delivery: impl FnOnce() -> Result<Delivery, u32>,
) -> u32 {
    // SAFETY: the caller's string.
    let Some(name) = (unsafe { name_of(name) }) else {
        return STATUS_INVALID_NAME;
    };
    if out.is_null() {
        return STATUS_INVALID_REQUEST;
    }
    match delivery() {
        Ok(delivery) => {
            // SAFETY: the caller's `int`.
            unsafe { out.write(register(name, delivery)) };
            STATUS_OK
        }
        Err(status) => status,
    }
}

/// `uint32_t notify_post(const char *name)`
unsafe extern "C" fn notify_post(name: *const c_char) -> u32 {
    // SAFETY: the caller's string.
    match unsafe { name_of(name) } {
        Some(name) => {
            post(&name);
            STATUS_OK
        }
        None => STATUS_INVALID_NAME,
    }
}

/// `uint32_t notify_register_check(const char *name, int *out_token)`
unsafe extern "C" fn notify_register_check(name: *const c_char, out: *mut c_int) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe { register_for(name, out, || Ok(Delivery::Check { posted: true })) }
}

/// `uint32_t notify_register_plain(const char *name, int *out_token)`
unsafe extern "C" fn notify_register_plain(name: *const c_char, out: *mut c_int) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe { register_for(name, out, || Ok(Delivery::Plain)) }
}

/// `uint32_t notify_register_dispatch(const char *name, int *out_token,
/// dispatch_queue_t queue, notify_handler_t handler)`
unsafe extern "C" fn notify_register_dispatch(
    name: *const c_char,
    out: *mut c_int,
    queue: u64,
    handler: u64,
) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe {
        register_for(name, out, || {
            if queue == 0 || handler == 0 {
                return Err(STATUS_INVALID_REQUEST);
            }
            let block = block::copy(handler).ok_or(STATUS_FAILED)?;
            object::retain(queue);
            Ok(Delivery::Block { block, queue })
        })
    }
}

/// `uint32_t notify_register_signal(const char *name, int sig, int *out_token)`
unsafe extern "C" fn notify_register_signal(
    name: *const c_char,
    signal: c_int,
    out: *mut c_int,
) -> u32 {
    // SAFETY: the caller's arguments.
    unsafe {
        register_for(name, out, || match crate::signal::signal_to_host(signal) {
            Some(signal) => Ok(Delivery::Signal(signal)),
            None => Err(STATUS_INVALID_SIGNAL),
        })
    }
}

/// `uint32_t notify_register_mach_port(const char *name, mach_port_t *, int
/// flags, int *out_token)`
unsafe extern "C" fn notify_register_mach_port(
    name: *const c_char,
    port: *mut space::Name,
    flags: c_int,
    out: *mut c_int,
) -> u32 {
    if port.is_null() {
        return STATUS_INVALID_PORT;
    }
    // SAFETY: the caller's arguments.
    unsafe {
        register_for(name, out, || {
            if flags & REUSE == 0 {
                let made = space::mach_port_allocate(space::TASK_SELF, space::RIGHT_RECEIVE, port);
                if made != crate::mach::kern::KERN_SUCCESS {
                    return Err(STATUS_FAILED);
                }
            }
            match space::address_of(*port) {
                Some(address) => Ok(Delivery::Port(address)),
                None => Err(STATUS_INVALID_PORT),
            }
        })
    }
}

/// `uint32_t notify_register_file_descriptor(const char *name, int
/// *notify_fd, int flags, int *out_token)`
///
/// The caller reads one end of a pipe. With `NOTIFY_REUSE` its descriptor is
/// the reading end this made for an earlier token, whose writing end is shared.
unsafe extern "C" fn notify_register_file_descriptor(
    name: *const c_char,
    fd: *mut c_int,
    flags: c_int,
    out: *mut c_int,
) -> u32 {
    /// Each reading end handed out, with its writing end.
    static PIPES: Mutex<Vec<(c_int, OwnedFd)>> = Mutex::new(Vec::new());

    if fd.is_null() {
        return STATUS_INVALID_FILE;
    }
    // SAFETY: the caller's arguments.
    unsafe {
        register_for(name, out, || {
            let mut pipes = PIPES.lock().unwrap_or_else(|e| e.into_inner());
            let writer = if flags & REUSE != 0 {
                let (_, writer) = pipes
                    .iter()
                    .rev()
                    .find(|(reader, _)| *reader == *fd)
                    .ok_or(STATUS_INVALID_FILE)?;
                writer.try_clone().map_err(|_| STATUS_FAILED)?
            } else {
                let mut ends = [0; 2];
                if libc::pipe(ends.as_mut_ptr()) != 0 {
                    return Err(STATUS_FAILED);
                }
                let [reader, writer] = ends;
                let writer = OwnedFd::from_raw_fd(writer);
                let ours = writer.try_clone().map_err(|_| STATUS_FAILED)?;
                pipes.push((reader, ours));
                fd.write(reader);
                writer
            };
            let flags = libc::fcntl(writer.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(writer.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
            Ok(Delivery::Descriptor(writer))
        })
    }
}

/// `uint32_t notify_check(int token, int *check)`: whether the name was posted
/// since the last call.
unsafe extern "C" fn notify_check(token: c_int, check: *mut c_int) -> u32 {
    if check.is_null() {
        return STATUS_INVALID_REQUEST;
    }
    let mut table = table();
    let Some(registration) = table.registrations.iter_mut().find(|r| r.token == token) else {
        return STATUS_INVALID_TOKEN;
    };
    let Delivery::Check { posted } = &mut registration.delivery else {
        return STATUS_INVALID_REQUEST;
    };
    // SAFETY: the caller's `int`.
    unsafe { check.write(c_int::from(std::mem::take(posted))) };
    STATUS_OK
}

/// `uint32_t notify_cancel(int token)`
extern "C" fn notify_cancel(token: c_int) -> u32 {
    let removed = {
        let mut table = table();
        let at = table.registrations.iter().position(|r| r.token == token);
        at.map(|at| table.registrations.swap_remove(at))
    };
    match removed {
        Some(Registration {
            delivery: Delivery::Block { block, queue },
            ..
        }) => {
            block::release(block);
            // SAFETY: the reference taken when it was registered.
            unsafe { object::release(queue) };
            STATUS_OK
        }
        Some(_) => STATUS_OK,
        None => STATUS_INVALID_TOKEN,
    }
}

/// The name `token` was registered for.
fn name_for(token: c_int) -> Option<String> {
    let table = table();
    let registration = table.registrations.iter().find(|r| r.token == token)?;
    Some(registration.name.clone())
}

/// `uint32_t notify_get_state(int token, uint64_t *state64)`
unsafe extern "C" fn notify_get_state(token: c_int, state: *mut u64) -> u32 {
    let Some(name) = name_for(token) else {
        return STATUS_INVALID_TOKEN;
    };
    if state.is_null() {
        return STATUS_INVALID_REQUEST;
    }
    // SAFETY: the caller's word.
    unsafe { state.write(CHANNEL.state(&name)) };
    STATUS_OK
}

/// `uint32_t notify_set_state(int token, uint64_t state64)`
extern "C" fn notify_set_state(token: c_int, state: u64) -> u32 {
    match name_for(token) {
        Some(name) if CHANNEL.set_state(&name, state) => STATUS_OK,
        Some(_) => STATUS_FAILED,
        None => STATUS_INVALID_TOKEN,
    }
}

/// `uint32_t notify_monitor_file(int token, char *path, int flags)`: also post
/// the token when a file changes.
///
/// FIXME (ACCURACY): refused; nothing watches the file.
extern "C" fn notify_monitor_file(_token: c_int, _path: *mut c_char, _flags: c_int) -> u32 {
    STATUS_INVALID_REQUEST
}

/// `uint32_t notify_suspend(int)`, `notify_resume(int)`: FIXME (ACCURACY):
/// accepted for a token there is, and posts are not held back.
extern "C" fn suspend_or_resume(token: c_int) -> u32 {
    match name_for(token) {
        Some(_) => STATUS_OK,
        None => STATUS_INVALID_TOKEN,
    }
}

extern "C" fn notify_is_valid_token(token: c_int) -> bool {
    name_for(token).is_some()
}

exports::exports! {
    functions in crate::library::SYSTEM_NOTIFY {
        "notify_post" => notify_post,
        "notify_register_check" => notify_register_check,
        "notify_register_plain" => notify_register_plain,
        "notify_register_dispatch" => notify_register_dispatch,
        "notify_register_signal" => notify_register_signal,
        "notify_register_mach_port" => notify_register_mach_port,
        "notify_register_file_descriptor" => notify_register_file_descriptor,
        "notify_check" => notify_check,
        "notify_cancel" => notify_cancel,
        "notify_get_state" => notify_get_state,
        "notify_set_state" => notify_set_state,
        "notify_monitor_file" => notify_monitor_file,
        "notify_suspend" | "notify_resume" => suspend_or_resume,
        "notify_is_valid_token" => notify_is_valid_token,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_token_reports_each_post_once() {
        let name = c"rosemary.test.check";
        let (mut token, mut posted) = (0, 0);
        // SAFETY: live locals and literals.
        unsafe {
            assert_eq!(notify_register_check(name.as_ptr(), &mut token), STATUS_OK);
            // Darwin's first check always says yes.
            notify_check(token, &mut posted);
            assert_eq!(posted, 1);
            notify_check(token, &mut posted);
            assert_eq!(posted, 0);
            deliver("rosemary.test.check");
            notify_check(token, &mut posted);
            assert_eq!(posted, 1);
            assert_eq!(notify_cancel(token), STATUS_OK);
            assert_eq!(notify_check(token, &mut posted), STATUS_INVALID_TOKEN);
        }
    }

    #[test]
    fn a_descriptor_token_reads_its_own_number() {
        let name = c"rosemary.test.descriptor";
        let (mut token, mut fd) = (0, -1);
        let mut bytes = [0u8; 4];
        // SAFETY: live locals and literals.
        unsafe {
            let made = notify_register_file_descriptor(name.as_ptr(), &mut fd, 0, &mut token);
            assert_eq!(made, STATUS_OK);
            deliver("rosemary.test.descriptor");
            assert_eq!(libc::read(fd, bytes.as_mut_ptr().cast(), 4), 4);
            libc::close(fd);
        }
        assert_eq!(c_int::from_be_bytes(bytes), token);
        notify_cancel(token);
    }
}
