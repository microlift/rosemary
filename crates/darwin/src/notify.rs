//! Darwin's `<notify.h>` (`libsystem_notify`) and `<dnsinfo.h>`
//! (`libsystem_configuration`) entry points.
//!
//! Verified against macOS 15 `libsystem_notify.dylib` and
//! `libsystem_configuration.dylib` (`Libnotify` client state machine and
//! `dnsinfo` client).
//!
//! FIXME (ACCURACY): notifications and 64-bit token state live in this
//! process's table rather than a prefix-wide `notifyd`, and `notify_monitor_file`
//! records the watched path without synthesizing host filesystem events.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};

pub const NOTIFY_STATUS_OK: u32 = 0;
pub const NOTIFY_STATUS_INVALID_NAME: u32 = 1;
pub const NOTIFY_STATUS_INVALID_TOKEN: u32 = 2;
pub const NOTIFY_STATUS_INVALID_PORT: u32 = 3;
pub const NOTIFY_STATUS_INVALID_FILE: u32 = 4;
pub const NOTIFY_STATUS_INVALID_REQUEST: u32 = 6;
pub const NOTIFY_STATUS_FAILED: u32 = 1_000_000;

pub const NOTIFY_TOKEN_INVALID: c_int = -1;
pub const NOTIFY_REUSE: c_int = 1;

const DNS_CONFIGURATION_NOTIFY_KEY: &CStr =
    c"com.apple.system.SystemConfiguration.dns_configuration";

static NEXT_TOKEN: AtomicI32 = AtomicI32::new(0);
static OPTIONS: AtomicU32 = AtomicU32::new(0);

#[static_init::dynamic]
static CENTER: Mutex<Center> = Mutex::new(Center::default());

#[derive(Default)]
struct Center {
    names: HashMap<Vec<u8>, NameEntry>,
    tokens: HashMap<c_int, Registration>,
    pipes: HashMap<c_int, Weak<PipeEntry>>,
    ports: HashMap<u32, Weak<PortEntry>>,
}

struct NameEntry {
    /// Starts at 1 so the first `notify_check` after `notify_register_check`
    /// reports `*check = 1`, matching `libsystem_notify`'s initial slot state.
    version: u32,
    state: u64,
    tokens: Vec<c_int>,
}

impl Default for NameEntry {
    fn default() -> Self {
        Self {
            version: 1,
            state: 0,
            tokens: Vec::new(),
        }
    }
}

struct PipeEntry {
    read_fd: c_int,
    write_fd: c_int,
}

impl Drop for PipeEntry {
    fn drop(&mut self) {
        // SAFETY: the registration owns both pipe ends through delivery.
        unsafe {
            let _ = crate::net::descriptor::close(self.read_fd);
            let _ = crate::net::descriptor::close(self.write_fd);
        }
    }
}

struct PortEntry {
    name: u32,
    allocated: bool,
}

impl Drop for PortEntry {
    fn drop(&mut self) {
        use crate::mach::space::{
            RIGHT_RECEIVE, TASK_SELF, mach_port_deallocate, mach_port_mod_refs,
        };
        let _ = mach_port_deallocate(TASK_SELF, self.name);
        if self.allocated {
            let _ = mach_port_mod_refs(TASK_SELF, self.name, RIGHT_RECEIVE, -1);
        }
    }
}

enum Delivery {
    Plain,
    Check,
    Signal(c_int),
    FileDescriptor(Arc<PipeEntry>),
    MachPort(Arc<PortEntry>),
    Dispatch(Arc<DispatchTarget>),
}

struct DispatchTarget {
    queue: u64,
    block: u64,
    token: c_int,
    cancelled: AtomicBool,
}

impl Drop for DispatchTarget {
    fn drop(&mut self) {
        crate::dispatch::block::release(self.block);
        // SAFETY: paired with `retain_entry` in `notify_register_dispatch`.
        unsafe { crate::dispatch::object::release_entry(self.queue) };
    }
}

struct Registration {
    name: Vec<u8>,
    is_self: bool,
    last_seen: u32,
    suspended: u32,
    pending: bool,
    monitored_file: Option<(Vec<u8>, c_int)>,
    delivery: Delivery,
}

enum PendingAction {
    Signal(c_int),
    FileDescriptor(Arc<PipeEntry>, c_int),
    MachPort(Arc<PortEntry>, c_int),
    Dispatch(Arc<DispatchTarget>),
}

fn next_token() -> c_int {
    loop {
        let prev = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        let candidate = prev.wrapping_add(1);
        if candidate > 0 {
            return candidate;
        }
    }
}

unsafe fn parse_name(name: *const c_char) -> Option<Vec<u8>> {
    if name.is_null() {
        return None;
    }
    // SAFETY: caller guarantees a NUL-terminated C string when non-null.
    Some(unsafe { CStr::from_ptr(name) }.to_bytes().to_vec())
}

fn is_self_name(name: &[u8]) -> bool {
    name.starts_with(b"self.")
}

fn register_locked(center: &mut Center, name: Vec<u8>, token: c_int, delivery: Delivery) {
    let is_self = is_self_name(&name);
    center
        .names
        .entry(name.clone())
        .or_default()
        .tokens
        .push(token);
    center.tokens.insert(
        token,
        Registration {
            name,
            is_self,
            last_seen: 0,
            suspended: 0,
            pending: false,
            monitored_file: None,
            delivery,
        },
    );
}

fn action_for(token: c_int, delivery: &Delivery) -> Option<PendingAction> {
    match delivery {
        Delivery::Plain | Delivery::Check => None,
        Delivery::Signal(sig) => Some(PendingAction::Signal(*sig)),
        Delivery::FileDescriptor(pipe) => {
            Some(PendingAction::FileDescriptor(Arc::clone(pipe), token))
        }
        Delivery::MachPort(port) => Some(PendingAction::MachPort(Arc::clone(port), token)),
        Delivery::Dispatch(target) => Some(PendingAction::Dispatch(Arc::clone(target))),
    }
}

unsafe extern "C" fn run_dispatch_delivery(context: *mut c_void) {
    // SAFETY: `context` came from `Arc::into_raw` in `execute_action`.
    let target = unsafe { Arc::from_raw(context.cast::<DispatchTarget>()) };
    if target.cancelled.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: `target.block` is a live `_Block_copy`d `notify_handler_t`
    // (`void (^)(int)`), so `invoke` at `INVOKE_OFFSET` takes `(block, token)`.
    unsafe {
        let invoke = ((target.block + crate::dispatch::block::INVOKE_OFFSET) as *const u64).read();
        if invoke != 0 {
            let invoke = core::mem::transmute::<u64, unsafe extern "C" fn(u64, c_int)>(invoke);
            crate::call_as_darwin!(invoke(target.block, target.token));
        }
    }
}

unsafe extern "C" fn drop_dispatch_target(context: *mut c_void) {
    // SAFETY: `context` came from `Arc::into_raw` in `notify_cancel`.
    unsafe { drop(Arc::from_raw(context.cast::<DispatchTarget>())) };
}

fn send_mach_notification(port: u32, token: c_int) -> u32 {
    #[repr(C)]
    struct EmptyMsg {
        msgh_bits: u32,
        msgh_size: u32,
        msgh_remote_port: u32,
        msgh_local_port: u32,
        msgh_voucher_port: u32,
        msgh_id: i32,
    }
    const SEND_MSG_NONBLOCK: i32 = 0x0000_0001 | 0x0000_0010;
    let mut msg = EmptyMsg {
        msgh_bits: crate::mach::msg::COPY_SEND,
        msgh_size: core::mem::size_of::<EmptyMsg>() as u32,
        msgh_remote_port: port,
        msgh_local_port: 0,
        msgh_voucher_port: 0,
        msgh_id: token,
    };
    // SAFETY: `msg` is a complete 24-byte `mach_msg_header_t` with zero timeout.
    let kr = unsafe {
        crate::mach::msg::mach_msg(
            (&raw mut msg).cast(),
            SEND_MSG_NONBLOCK,
            msg.msgh_size,
            0,
            0,
            0,
            0,
        )
    };
    if kr == crate::mach::kern::KERN_SUCCESS {
        NOTIFY_STATUS_OK
    } else {
        NOTIFY_STATUS_FAILED
    }
}

fn execute_action(action: PendingAction) {
    match action {
        PendingAction::Signal(sig) => {
            let _ = crate::signal::entry::kill_(crate::process::getpid(), sig);
        }
        PendingAction::FileDescriptor(pipe, token) => {
            let bytes = (token as u32).to_be_bytes();
            // SAFETY: `bytes` is 4 readable stack bytes written to our pipe fd.
            let _ = unsafe { libc::write(pipe.write_fd, bytes.as_ptr().cast(), bytes.len()) };
        }
        PendingAction::MachPort(port, token) => {
            let _ = send_mach_notification(port.name, token);
        }
        PendingAction::Dispatch(target) => {
            let queue = target.queue;
            let raw = Arc::into_raw(target) as usize as u64;
            // SAFETY: `run_dispatch_delivery` reclaims the `Arc` on `queue`.
            unsafe {
                crate::dispatch::queue::async_f(
                    queue,
                    raw,
                    run_dispatch_delivery as *const () as usize as u64,
                );
            }
        }
    }
}

/// `void *dns_configuration_copy(void)`.
///
/// Queries `configd`'s `com.apple.SystemConfiguration.DNSConfiguration` service
/// on macOS and returns `NULL` whenever that service is unavailable, causing
/// `libresolv.9.dylib` (`res_9_vinit`) to fall back to `/etc/resolv.conf`.
pub unsafe extern "C" fn dns_configuration_copy() -> *mut c_void {
    core::ptr::null_mut()
}

/// `void dns_configuration_free(void *config)`.
pub unsafe extern "C" fn dns_configuration_free(config: *mut c_void) {
    if !config.is_null() {
        // SAFETY: non-null configurations come from `malloc` in `dns_configuration_copy`.
        unsafe { libc::free(config) };
    }
}

/// `const char *dns_configuration_notify_key(void)`.
pub unsafe extern "C" fn dns_configuration_notify_key() -> *const c_char {
    DNS_CONFIGURATION_NOTIFY_KEY.as_ptr()
}

/// `void notify_set_options(uint32_t opts)`.
pub unsafe extern "C" fn notify_set_options(opts: u32) {
    OPTIONS.store(opts, Ordering::Relaxed);
}

/// `uint32_t notify_register_check(const char *name, int *out_token)`.
pub unsafe extern "C" fn notify_register_check(name: *const c_char, out_token: *mut c_int) -> u32 {
    let Some(name) = (unsafe { parse_name(name) }) else {
        return NOTIFY_STATUS_INVALID_NAME;
    };
    if out_token.is_null() {
        return NOTIFY_STATUS_FAILED;
    }
    // SAFETY: `out_token` was checked non-null; `libsystem_notify` writes `-1` first.
    unsafe { *out_token = NOTIFY_TOKEN_INVALID };
    let token = next_token();
    let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    register_locked(&mut center, name, token, Delivery::Check);
    drop(center);
    unsafe { *out_token = token };
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_register_plain(const char *name, int *out_token)`.
pub unsafe extern "C" fn notify_register_plain(name: *const c_char, out_token: *mut c_int) -> u32 {
    let Some(name) = (unsafe { parse_name(name) }) else {
        return NOTIFY_STATUS_INVALID_NAME;
    };
    if out_token.is_null() {
        return NOTIFY_STATUS_FAILED;
    }
    let token = next_token();
    let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    register_locked(&mut center, name, token, Delivery::Plain);
    drop(center);
    // SAFETY: `out_token` was checked non-null above.
    unsafe { *out_token = token };
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_register_signal(const char *name, int sig, int *out_token)`.
pub unsafe extern "C" fn notify_register_signal(
    name: *const c_char,
    sig: c_int,
    out_token: *mut c_int,
) -> u32 {
    let Some(name) = (unsafe { parse_name(name) }) else {
        return NOTIFY_STATUS_INVALID_NAME;
    };
    if out_token.is_null() {
        return NOTIFY_STATUS_FAILED;
    }
    let token = next_token();
    let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    register_locked(&mut center, name, token, Delivery::Signal(sig));
    drop(center);
    // SAFETY: `out_token` was checked non-null above.
    unsafe { *out_token = token };
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_register_file_descriptor(const char *name, int *notify_fd, int flags, int *out_token)`.
pub unsafe extern "C" fn notify_register_file_descriptor(
    name: *const c_char,
    notify_fd: *mut c_int,
    flags: c_int,
    out_token: *mut c_int,
) -> u32 {
    let Some(name) = (unsafe { parse_name(name) }) else {
        return NOTIFY_STATUS_INVALID_NAME;
    };
    if notify_fd.is_null() {
        return NOTIFY_STATUS_INVALID_FILE;
    }
    if out_token.is_null() {
        return NOTIFY_STATUS_FAILED;
    }

    let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    let pipe = if (flags & NOTIFY_REUSE) != 0 {
        // SAFETY: `notify_fd` was checked non-null above.
        let requested = unsafe { *notify_fd };
        let Some(entry) = center.pipes.get(&requested).and_then(Weak::upgrade) else {
            return NOTIFY_STATUS_INVALID_FILE;
        };
        entry
    } else {
        let mut fds = [-1; 2];
        // SAFETY: `fds` is a writable two-`int` array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
            return NOTIFY_STATUS_FAILED;
        }
        // Avoid stalling `notify_post` if a guest never drains its notification pipe.
        unsafe {
            let current = libc::fcntl(fds[1], libc::F_GETFL);
            if current >= 0 {
                let _ = libc::fcntl(fds[1], libc::F_SETFL, current | libc::O_NONBLOCK);
            }
        }
        let entry = Arc::new(PipeEntry {
            read_fd: fds[0],
            write_fd: fds[1],
        });
        center.pipes.retain(|_, entry| entry.strong_count() != 0);
        center.pipes.insert(entry.read_fd, Arc::downgrade(&entry));
        // SAFETY: `notify_fd` was checked non-null above.
        unsafe { *notify_fd = fds[0] };
        entry
    };

    let token = next_token();
    register_locked(&mut center, name, token, Delivery::FileDescriptor(pipe));
    drop(center);
    // SAFETY: `out_token` was checked non-null above.
    unsafe { *out_token = token };
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_register_mach_port(const char *name, mach_port_t *notify_port, int flags, int *out_token)`.
pub unsafe extern "C" fn notify_register_mach_port(
    name: *const c_char,
    notify_port: *mut u32,
    flags: c_int,
    out_token: *mut c_int,
) -> u32 {
    let Some(name) = (unsafe { parse_name(name) }) else {
        return NOTIFY_STATUS_INVALID_NAME;
    };
    if notify_port.is_null() {
        return NOTIFY_STATUS_INVALID_PORT;
    }
    if out_token.is_null() {
        return NOTIFY_STATUS_FAILED;
    }

    let task = crate::mach::space::TASK_SELF;
    let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    let port = if (flags & NOTIFY_REUSE) != 0 {
        // SAFETY: `notify_port` was checked non-null above.
        let existing = unsafe { *notify_port };
        if existing == crate::mach::space::MACH_PORT_NULL {
            return NOTIFY_STATUS_FAILED;
        }
        if let Some(entry) = center.ports.get(&existing).and_then(Weak::upgrade) {
            entry
        } else {
            let kr = crate::mach::space::mach_port_insert_right(
                task,
                existing,
                existing,
                crate::mach::msg::MAKE_SEND,
            );
            if kr != crate::mach::kern::KERN_SUCCESS {
                return NOTIFY_STATUS_FAILED;
            }
            Arc::new(PortEntry {
                name: existing,
                allocated: false,
            })
        }
    } else {
        let mut allocated = crate::mach::space::MACH_PORT_NULL;
        if unsafe {
            crate::mach::space::mach_port_allocate(
                task,
                crate::mach::space::RIGHT_RECEIVE,
                &raw mut allocated,
            )
        } != crate::mach::kern::KERN_SUCCESS
        {
            return NOTIFY_STATUS_FAILED;
        }
        if crate::mach::space::mach_port_insert_right(
            task,
            allocated,
            allocated,
            crate::mach::msg::MAKE_SEND,
        ) != crate::mach::kern::KERN_SUCCESS
        {
            let _ = crate::mach::space::mach_port_mod_refs(
                task,
                allocated,
                crate::mach::space::RIGHT_RECEIVE,
                -1,
            );
            return NOTIFY_STATUS_FAILED;
        }
        // SAFETY: `notify_port` was checked non-null above.
        unsafe { *notify_port = allocated };
        Arc::new(PortEntry {
            name: allocated,
            allocated: true,
        })
    };

    center.ports.retain(|_, entry| entry.strong_count() != 0);
    center.ports.insert(port.name, Arc::downgrade(&port));
    let token = next_token();
    register_locked(&mut center, name, token, Delivery::MachPort(port));
    drop(center);
    // SAFETY: `out_token` was checked non-null above.
    unsafe { *out_token = token };
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_register_dispatch(const char *name, int *out_token, dispatch_queue_t queue, notify_handler_t handler)`.
pub unsafe extern "C" fn notify_register_dispatch(
    name: *const c_char,
    out_token: *mut c_int,
    queue: u64,
    handler: u64,
) -> u32 {
    if queue == 0 || handler == 0 || out_token.is_null() {
        return NOTIFY_STATUS_FAILED;
    }
    let Some(name) = (unsafe { parse_name(name) }) else {
        return NOTIFY_STATUS_INVALID_NAME;
    };
    let Some(copied_block) = crate::dispatch::block::copy(handler) else {
        return NOTIFY_STATUS_FAILED;
    };
    // SAFETY: `queue` is non-zero; `DispatchTarget::drop` balances this retain.
    unsafe { crate::dispatch::object::retain_entry(queue) };
    let token = next_token();
    let target = Arc::new(DispatchTarget {
        queue,
        block: copied_block,
        token,
        cancelled: AtomicBool::new(false),
    });
    let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    register_locked(&mut center, name, token, Delivery::Dispatch(target));
    drop(center);
    // SAFETY: `out_token` was checked non-null above.
    unsafe { *out_token = token };
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_check(int token, int *check)`.
pub unsafe extern "C" fn notify_check(token: c_int, check: *mut c_int) -> u32 {
    if check.is_null() {
        return NOTIFY_STATUS_FAILED;
    }
    let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(reg_name) = center.tokens.get(&token).map(|r| r.name.clone()) else {
        return NOTIFY_STATUS_INVALID_TOKEN;
    };
    let Some(version) = center.names.get(&reg_name).map(|n| n.version) else {
        return NOTIFY_STATUS_INVALID_TOKEN;
    };
    let reg = center.tokens.get_mut(&token).expect("token just found");
    let changed = if reg.last_seen != version {
        reg.last_seen = version;
        1
    } else {
        0
    };
    drop(center);
    // SAFETY: `check` was checked non-null above.
    unsafe { *check = changed };
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_peek(int token, uint32_t *val)`.
pub unsafe extern "C" fn notify_peek(token: c_int, val: *mut u32) -> u32 {
    let center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(reg) = center.tokens.get(&token) else {
        return NOTIFY_STATUS_INVALID_TOKEN;
    };
    if !reg.is_self && !matches!(reg.delivery, Delivery::Check) {
        return NOTIFY_STATUS_INVALID_REQUEST;
    }
    if val.is_null() {
        return NOTIFY_STATUS_FAILED;
    }
    let Some(entry) = center.names.get(&reg.name) else {
        return NOTIFY_STATUS_INVALID_TOKEN;
    };
    let version = entry.version;
    drop(center);
    // SAFETY: `val` was checked non-null above.
    unsafe { *val = version };
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_get_state(int token, uint64_t *state64)`.
pub unsafe extern "C" fn notify_get_state(token: c_int, state64: *mut u64) -> u32 {
    let center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(reg) = center.tokens.get(&token) else {
        return NOTIFY_STATUS_INVALID_TOKEN;
    };
    if state64.is_null() {
        return NOTIFY_STATUS_FAILED;
    }
    let Some(entry) = center.names.get(&reg.name) else {
        return NOTIFY_STATUS_INVALID_NAME;
    };
    let state = entry.state;
    drop(center);
    // SAFETY: `state64` was checked non-null above.
    unsafe { *state64 = state };
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_set_state(int token, uint64_t state64)`.
pub unsafe extern "C" fn notify_set_state(token: c_int, state64: u64) -> u32 {
    let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(name) = center.tokens.get(&token).map(|r| r.name.clone()) else {
        return NOTIFY_STATUS_INVALID_TOKEN;
    };
    let Some(entry) = center.names.get_mut(&name) else {
        return NOTIFY_STATUS_INVALID_NAME;
    };
    entry.state = state64;
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_post(const char *name)`.
pub unsafe extern "C" fn notify_post(name: *const c_char) -> u32 {
    let Some(name) = (unsafe { parse_name(name) }) else {
        return NOTIFY_STATUS_INVALID_NAME;
    };
    let actions = {
        let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = center.names.get_mut(&name) else {
            return NOTIFY_STATUS_OK;
        };
        entry.version = entry.version.wrapping_add(1);
        let tokens = entry.tokens.clone();
        let mut actions = Vec::new();
        for token in tokens {
            let Some(reg) = center.tokens.get_mut(&token) else {
                continue;
            };
            if reg.suspended > 0 {
                reg.pending = true;
                continue;
            }
            reg.pending = false;
            if let Some(action) = action_for(token, &reg.delivery) {
                actions.push(action);
            }
        }
        actions
    };
    for action in actions {
        execute_action(action);
    }
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_simple_post(const char *name)`.
pub unsafe extern "C" fn notify_simple_post(name: *const c_char) -> u32 {
    unsafe { notify_post(name) }
}

/// `bool notify_is_valid_token(int val)`.
pub unsafe extern "C" fn notify_is_valid_token(val: c_int) -> bool {
    let center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    center.tokens.contains_key(&val)
}

/// `uint32_t notify_suspend(int token)`.
pub unsafe extern "C" fn notify_suspend(token: c_int) -> u32 {
    let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(reg) = center.tokens.get_mut(&token) else {
        return NOTIFY_STATUS_INVALID_TOKEN;
    };
    reg.suspended = reg.suspended.saturating_add(1);
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_resume(int token)`.
pub unsafe extern "C" fn notify_resume(token: c_int) -> u32 {
    let action = {
        let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
        let Some(reg) = center.tokens.get_mut(&token) else {
            return NOTIFY_STATUS_INVALID_TOKEN;
        };
        reg.suspended = reg.suspended.saturating_sub(1);
        if reg.suspended == 0 && reg.pending {
            reg.pending = false;
            action_for(token, &reg.delivery)
        } else {
            None
        }
    };
    if let Some(action) = action {
        execute_action(action);
    }
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_monitor_file(int token, const char *path, int flags)`.
pub unsafe extern "C" fn notify_monitor_file(
    token: c_int,
    path: *const c_char,
    flags: c_int,
) -> u32 {
    let Some(path) = (unsafe { parse_name(path) }) else {
        return NOTIFY_STATUS_INVALID_REQUEST;
    };
    let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(reg) = center.tokens.get_mut(&token) else {
        return NOTIFY_STATUS_INVALID_TOKEN;
    };
    if reg.is_self || reg.monitored_file.is_some() {
        return NOTIFY_STATUS_INVALID_REQUEST;
    }
    reg.monitored_file = Some((path, flags));
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_get_event(int token, int *ev, char *buf, int *len)`.
pub unsafe extern "C" fn notify_get_event(
    _token: c_int,
    ev: *mut c_int,
    _buf: *mut c_char,
    len: *mut c_int,
) -> u32 {
    if !ev.is_null() {
        // SAFETY: `ev` was checked non-null above.
        unsafe { *ev = 0 };
    }
    if !len.is_null() {
        // SAFETY: `len` was checked non-null above.
        unsafe { *len = 0 };
    }
    NOTIFY_STATUS_OK
}

/// `uint32_t notify_cancel(int token)`.
pub unsafe extern "C" fn notify_cancel(token: c_int) -> u32 {
    let delivery = {
        let mut center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
        let Some(reg) = center.tokens.remove(&token) else {
            return NOTIFY_STATUS_INVALID_TOKEN;
        };
        let remove_name = if let Some(entry) = center.names.get_mut(&reg.name) {
            entry.tokens.retain(|&t| t != token);
            entry.tokens.is_empty()
        } else {
            false
        };
        if remove_name {
            center.names.remove(&reg.name);
        }

        if let Delivery::Dispatch(target) = &reg.delivery {
            target.cancelled.store(true, Ordering::Release);
        }
        reg.delivery
    };

    if let Delivery::Dispatch(target) = delivery {
        let queue = target.queue;
        let raw = Arc::into_raw(target) as usize as u64;
        // Release the copied block asynchronously on `queue`, matching
        // `libsystem_notify`'s `registration_node_delete_locked`.
        unsafe {
            crate::dispatch::queue::async_f(
                queue,
                raw,
                drop_dispatch_target as *const () as usize as u64,
            );
        }
    }

    NOTIFY_STATUS_OK
}

exports::exports! {
    functions {
        "dns_configuration_copy" => dns_configuration_copy,
        "dns_configuration_free" => dns_configuration_free,
        "dns_configuration_notify_key" => dns_configuration_notify_key,
        "notify_register_check" => notify_register_check,
        "notify_register_plain" => notify_register_plain,
        "notify_register_signal" => notify_register_signal,
        "notify_register_file_descriptor" => notify_register_file_descriptor,
        "notify_register_mach_port" => notify_register_mach_port,
        "notify_register_dispatch" => notify_register_dispatch,
        "notify_check" => notify_check,
        "notify_peek" => notify_peek,
        "notify_get_state" => notify_get_state,
        "notify_set_state" => notify_set_state,
        "notify_post" => notify_post,
        "notify_simple_post" => notify_simple_post,
        "notify_cancel" => notify_cancel,
        "notify_suspend" => notify_suspend,
        "notify_resume" => notify_resume,
        "notify_is_valid_token" => notify_is_valid_token,
        "notify_monitor_file" => notify_monitor_file,
        "notify_get_event" => notify_get_event,
        "notify_set_options" => notify_set_options,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_configuration_contract_matches_macos_system_configuration() {
        unsafe {
            let key = dns_configuration_notify_key();
            assert!(!key.is_null());
            assert_eq!(
                CStr::from_ptr(key),
                c"com.apple.system.SystemConfiguration.dns_configuration"
            );
            assert!(dns_configuration_copy().is_null());
            dns_configuration_free(core::ptr::null_mut());
        }
    }

    #[test]
    fn register_check_reports_initial_change_then_tracks_posts_and_state() {
        unsafe {
            let mut token = -99;
            assert_eq!(
                notify_register_check(core::ptr::null(), &raw mut token),
                NOTIFY_STATUS_INVALID_NAME
            );
            assert_eq!(token, -99);
            assert_eq!(
                notify_register_check(c"com.example.notify.check".as_ptr(), core::ptr::null_mut()),
                NOTIFY_STATUS_FAILED
            );

            assert_eq!(
                notify_register_check(c"com.example.notify.check".as_ptr(), &raw mut token),
                NOTIFY_STATUS_OK
            );
            assert!(token > 0);
            assert!(notify_is_valid_token(token));

            let mut check = 0;
            assert_eq!(
                notify_check(token, core::ptr::null_mut()),
                NOTIFY_STATUS_FAILED
            );
            assert_eq!(notify_check(token, &raw mut check), NOTIFY_STATUS_OK);
            assert_eq!(check, 1, "first check after registration reports 1");

            assert_eq!(notify_check(token, &raw mut check), NOTIFY_STATUS_OK);
            assert_eq!(check, 0, "second check without post reports 0");

            let mut state = 123u64;
            assert_eq!(notify_get_state(token, &raw mut state), NOTIFY_STATUS_OK);
            assert_eq!(state, 0);
            assert_eq!(
                notify_set_state(token, 0xdead_beef_cafe_babe),
                NOTIFY_STATUS_OK
            );
            assert_eq!(notify_get_state(token, &raw mut state), NOTIFY_STATUS_OK);
            assert_eq!(state, 0xdead_beef_cafe_babe);

            assert_eq!(
                notify_post(c"com.example.notify.check".as_ptr()),
                NOTIFY_STATUS_OK
            );
            assert_eq!(notify_check(token, &raw mut check), NOTIFY_STATUS_OK);
            assert_eq!(check, 1);
            assert_eq!(notify_check(token, &raw mut check), NOTIFY_STATUS_OK);
            assert_eq!(check, 0);

            assert_eq!(notify_cancel(token), NOTIFY_STATUS_OK);
            assert!(!notify_is_valid_token(token));
            assert_eq!(notify_cancel(token), NOTIFY_STATUS_INVALID_TOKEN);
            assert_eq!(
                notify_check(token, &raw mut check),
                NOTIFY_STATUS_INVALID_TOKEN
            );
        }
    }

    #[test]
    fn cancellation_keeps_an_in_flight_pipe_delivery_alive() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let mut fd = -1;
        let mut token = -1;
        assert_eq!(
            unsafe {
                notify_register_file_descriptor(
                    c"self.notify.delivery-lifetime".as_ptr(),
                    &raw mut fd,
                    0,
                    &raw mut token,
                )
            },
            NOTIFY_STATUS_OK
        );
        let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        assert!(duplicate >= 0);
        let read_end = unsafe { OwnedFd::from_raw_fd(duplicate) };
        let action = {
            let center = CENTER.lock().unwrap_or_else(|e| e.into_inner());
            action_for(token, &center.tokens.get(&token).unwrap().delivery).unwrap()
        };

        assert_eq!(unsafe { notify_cancel(token) }, NOTIFY_STATUS_OK);
        execute_action(action);
        let mut bytes = [0; 4];
        assert_eq!(
            unsafe { libc::read(read_end.as_raw_fd(), bytes.as_mut_ptr().cast(), 4) },
            4
        );
        assert_eq!(c_int::from_be_bytes(bytes), token);
    }

    #[test]
    fn file_descriptor_writes_big_endian_tokens_and_refcounts_reused_pipes() {
        unsafe {
            let mut fd = -1;
            let mut t1 = -1;
            let mut t2 = -1;

            assert_eq!(
                notify_register_file_descriptor(
                    c"com.example.notify.fd1".as_ptr(),
                    core::ptr::null_mut(),
                    0,
                    &raw mut t1,
                ),
                NOTIFY_STATUS_INVALID_FILE
            );
            assert_eq!(
                notify_register_file_descriptor(
                    c"com.example.notify.fd1".as_ptr(),
                    &raw mut fd,
                    NOTIFY_REUSE,
                    &raw mut t1,
                ),
                NOTIFY_STATUS_INVALID_FILE
            );

            assert_eq!(
                notify_register_file_descriptor(
                    c"com.example.notify.fd1".as_ptr(),
                    &raw mut fd,
                    0,
                    &raw mut t1,
                ),
                NOTIFY_STATUS_OK
            );
            assert!(fd >= 0 && t1 > 0);

            assert_eq!(
                notify_register_file_descriptor(
                    c"com.example.notify.fd2".as_ptr(),
                    &raw mut fd,
                    NOTIFY_REUSE,
                    &raw mut t2,
                ),
                NOTIFY_STATUS_OK
            );
            assert!(t2 > t1);

            assert_eq!(notify_suspend(t1), NOTIFY_STATUS_OK);
            assert_eq!(
                notify_post(c"com.example.notify.fd1".as_ptr()),
                NOTIFY_STATUS_OK
            );
            assert_eq!(
                notify_post(c"com.example.notify.fd2".as_ptr()),
                NOTIFY_STATUS_OK
            );

            let mut buf = [0u8; 4];
            assert_eq!(libc::read(fd, buf.as_mut_ptr().cast(), 4), 4);
            assert_eq!(u32::from_be_bytes(buf) as c_int, t2);

            assert_eq!(notify_resume(t1), NOTIFY_STATUS_OK);
            assert_eq!(libc::read(fd, buf.as_mut_ptr().cast(), 4), 4);
            assert_eq!(u32::from_be_bytes(buf) as c_int, t1);

            // Cancelling the first token leaves the shared pipe open for `t2`.
            assert_eq!(notify_cancel(t1), NOTIFY_STATUS_OK);
            assert_eq!(
                notify_post(c"com.example.notify.fd2".as_ptr()),
                NOTIFY_STATUS_OK
            );
            assert_eq!(libc::read(fd, buf.as_mut_ptr().cast(), 4), 4);
            assert_eq!(u32::from_be_bytes(buf) as c_int, t2);

            let eof_probe = libc::dup(fd);
            assert!(eof_probe >= 0);
            assert_eq!(notify_cancel(t2), NOTIFY_STATUS_OK);
            assert_eq!(
                libc::read(eof_probe, buf.as_mut_ptr().cast(), 4),
                0,
                "closing the last token closes the pipe writer"
            );
            let _ = libc::close(eof_probe);
            assert_eq!(
                notify_register_file_descriptor(
                    c"com.example.notify.fd2".as_ptr(),
                    &raw mut fd,
                    NOTIFY_REUSE,
                    &raw mut t2,
                ),
                NOTIFY_STATUS_INVALID_FILE
            );
        }
    }

    #[test]
    fn monitor_file_accepts_regular_tokens_and_rejects_self_or_duplicate() {
        unsafe {
            let mut sys_token = -1;
            let mut self_token = -1;
            assert_eq!(
                notify_register_check(
                    c"com.apple.system.dns.resolver.dir".as_ptr(),
                    &raw mut sys_token
                ),
                NOTIFY_STATUS_OK
            );
            assert_eq!(
                notify_monitor_file(sys_token, core::ptr::null(), 0),
                NOTIFY_STATUS_INVALID_REQUEST
            );
            assert_eq!(
                notify_monitor_file(sys_token, c"/private/etc/resolver".as_ptr(), 0),
                NOTIFY_STATUS_OK
            );
            assert_eq!(
                notify_monitor_file(sys_token, c"/private/etc/resolver".as_ptr(), 0),
                NOTIFY_STATUS_INVALID_REQUEST
            );

            assert_eq!(
                notify_register_check(c"self.local.test".as_ptr(), &raw mut self_token),
                NOTIFY_STATUS_OK
            );
            assert_eq!(
                notify_monitor_file(self_token, c"/tmp".as_ptr(), 0),
                NOTIFY_STATUS_INVALID_REQUEST
            );

            assert_eq!(notify_cancel(sys_token), NOTIFY_STATUS_OK);
            assert_eq!(notify_cancel(self_token), NOTIFY_STATUS_OK);
        }
    }
}
