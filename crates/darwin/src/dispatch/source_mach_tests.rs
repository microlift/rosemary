use super::*;
use crate::mach::{msg, space};
use std::sync::atomic::{AtomicBool, AtomicU32};

const MACH_SEND_MSG: i32 = 1;
const MACH_RCV_MSG: i32 = 2;
const MACH_RCV_TIMEOUT: i32 = 0x100;

fn port() -> space::Name {
    let mut name = 0;
    unsafe {
        assert_eq!(
            space::mach_port_allocate(space::TASK_SELF, space::RIGHT_RECEIVE, &mut name),
            0
        )
    };
    assert_eq!(
        space::mach_port_insert_right(space::TASK_SELF, name, name, msg::MAKE_SEND),
        0
    );
    name
}

fn send(port: space::Name, id: u32) {
    let mut header = [msg::COPY_SEND, 24, port, 0, 0, id];
    unsafe {
        assert_eq!(
            msg::mach_msg(
                header.as_mut_ptr().cast(),
                MACH_SEND_MSG,
                size_of_val(&header) as u32,
                0,
                0,
                0,
                0
            ),
            0
        )
    };
}

fn receive(port: space::Name) -> u32 {
    let mut buffer = [0u32; 32];
    unsafe {
        assert_eq!(
            msg::mach_msg(
                buffer.as_mut_ptr().cast(),
                MACH_RCV_MSG | MACH_RCV_TIMEOUT,
                0,
                size_of_val(&buffer) as u32,
                port,
                0,
                0
            ),
            0
        )
    };
    buffer[5]
}

fn wait(condition: impl Fn() -> bool) {
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !condition() {
        assert!(std::time::Instant::now() < limit, "callback timed out");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

unsafe extern "C" fn barrier(_context: *mut c_void) {}

fn flush(queue: u64) {
    unsafe { queue::sync_f(queue, 0, barrier as *const () as u64) };
}

struct Context {
    source: AtomicU64,
    port: space::Name,
    ids: Mutex<Vec<u32>>,
    cancelled: AtomicBool,
}

unsafe extern "C" fn consume(context: *mut c_void) {
    let context = unsafe { &*(context as *const Context) };
    assert_eq!(
        unsafe { get_data(context.source.load(Ordering::Acquire)) },
        DISPATCH_MACH_RECV_MESSAGE
    );
    let id = receive(context.port);
    context.ids.lock().unwrap().push(id);
}

unsafe extern "C" fn cancelled(context: *mut c_void) {
    let context = unsafe { &*(context as *const Context) };
    let source = context.source.load(Ordering::Acquire);
    assert_eq!(unsafe { get_handle(source) }, u64::from(context.port));
    assert_eq!(unsafe { get_data(source) }, 0);
    context.cancelled.store(true, Ordering::Release);
}

#[test]
fn mach_readiness_leaves_messages_for_the_handler_and_rearms_after_each_call() {
    let port = port();
    let queue = queue::create_serial("Mach receive source");
    let context = Box::new(Context {
        source: AtomicU64::new(0),
        port,
        ids: Mutex::new(Vec::new()),
        cancelled: AtomicBool::new(false),
    });
    let source = unsafe { create(type_mach_recv(), u64::from(port), 0, queue) };
    assert_ne!(source, 0);
    context.source.store(source, Ordering::Release);
    unsafe {
        object::set_context(source, (&*context as *const Context).cast_mut().cast());
        set_event_handler_f(source, consume as *const () as u64);
        set_cancel_handler_f(source, cancelled as *const () as u64);
    }
    send(port, 11);
    send(port, 22);
    assert!(context.ids.lock().unwrap().is_empty());
    resume(source);
    wait(|| context.ids.lock().unwrap().len() == 2);
    send(port, 33);
    wait(|| context.ids.lock().unwrap().len() == 3);
    assert_eq!(*context.ids.lock().unwrap(), [11, 22, 33]);
    unsafe {
        cancel(source);
        object::release(source);
    }
    wait(|| context.cancelled.load(Ordering::Acquire));
    flush(queue);
    send(port, 44);
    assert_eq!(
        receive(port),
        44,
        "cancellation must not destroy the receive right"
    );
    assert_eq!(space::mach_port_destroy(space::TASK_SELF, port), 0);
    unsafe { object::release(queue) };
}

struct SharedPort {
    source: AtomicU64,
    calls: AtomicU32,
}

unsafe extern "C" fn observe(context: *mut c_void) {
    let context = unsafe { &*(context as *const SharedPort) };
    let source = context.source.load(Ordering::Acquire);
    assert_eq!(unsafe { get_data(source) }, DISPATCH_MACH_RECV_MESSAGE);
    context.calls.fetch_add(1, Ordering::Release);
    unsafe { cancel(source) };
}

#[test]
fn independent_sources_can_watch_one_receive_right() {
    let port = port();
    let queue = queue::create_serial("shared Mach receive source");
    let contexts = [
        SharedPort {
            source: AtomicU64::new(0),
            calls: AtomicU32::new(0),
        },
        SharedPort {
            source: AtomicU64::new(0),
            calls: AtomicU32::new(0),
        },
    ];
    for context in &contexts {
        let source = unsafe { create(type_mach_recv(), u64::from(port), 0, queue) };
        context.source.store(source, Ordering::Release);
        unsafe {
            object::set_context(source, (context as *const SharedPort).cast_mut().cast());
            set_event_handler_f(source, observe as *const () as u64);
        }
        resume(source);
    }
    send(port, 77);
    wait(|| {
        contexts
            .iter()
            .all(|c| c.calls.load(Ordering::Acquire) == 1)
    });
    flush(queue);
    assert_eq!(receive(port), 77);
    for context in &contexts {
        unsafe { object::release(context.source.load(Ordering::Acquire)) };
    }
    assert_eq!(space::mach_port_destroy(space::TASK_SELF, port), 0);
    unsafe { object::release(queue) };
}

#[test]
fn mach_source_creation_matches_native_scalar_widths_and_rejects_unported_peek() {
    unsafe {
        assert_eq!(create(type_mach_recv(), 0, 0, 0), 0);
        assert_eq!(create(type_mach_recv(), 42, 1, 0), 0);
        assert_eq!(
            create(type_mach_recv(), 42, u64::from(MACH_RCV_SYNC_PEEK), 0),
            0
        );
        let source = create(type_mach_recv(), (1u64 << 32) | 42, 1u64 << 32, 0);
        assert_ne!(source, 0);
        assert_eq!(get_handle(source), 42);
        assert_eq!(get_mask(source), 0);
        cancel(source);
        resume(source);
        object::release(source);
    }
}

struct DisposeContext {
    source: AtomicU64,
    caller: std::thread::ThreadId,
    disposed_on: Mutex<Option<std::thread::ThreadId>>,
    cancelled: AtomicBool,
}

#[repr(C)]
struct TestBlock {
    isa: u64,
    flags: u32,
    reserved: u32,
    invoke: u64,
    descriptor: u64,
    context: *const DisposeContext,
}

extern "C" fn copy(block: u64) -> u64 {
    block
}
extern "C" fn release(block: u64) {
    let context = unsafe { &*(*(block as *const TestBlock)).context };
    let source = context.source.load(Ordering::Acquire);
    assert_eq!(unsafe { get_handle(source) }, 123);
    unsafe { cancel(source) };
    assert_ne!(std::thread::current().id(), context.caller);
    *context.disposed_on.lock().unwrap() = Some(std::thread::current().id());
}

unsafe extern "C" fn after_dispose(context: *mut c_void) {
    let context = unsafe { &*(context as *const DisposeContext) };
    assert_eq!(
        *context.disposed_on.lock().unwrap(),
        Some(std::thread::current().id())
    );
    assert_eq!(
        unsafe { get_data(context.source.load(Ordering::Acquire)) },
        0
    );
    context.cancelled.store(true, Ordering::Release);
}

#[test]
fn cancellation_disposes_on_the_target_queue_and_retains_the_source_during_reentrant_callouts() {
    let queue = queue::create_serial("reentrant source disposal");
    let context = Box::new(DisposeContext {
        source: AtomicU64::new(0),
        caller: std::thread::current().id(),
        disposed_on: Mutex::new(None),
        cancelled: AtomicBool::new(false),
    });
    let block = TestBlock {
        isa: 0,
        flags: 0,
        reserved: 0,
        invoke: 0,
        descriptor: 0,
        context: &*context,
    };
    block::set_runtime(copy as *const () as u64, release as *const () as u64);
    unsafe {
        let source = create(type_data_add(), 123, 0, queue);
        context.source.store(source, Ordering::Release);
        object::set_context(
            source,
            (&*context as *const DisposeContext).cast_mut().cast(),
        );
        set_event_handler(source, &block as *const TestBlock as u64);
        set_cancel_handler_f(source, after_dispose as *const () as u64);
        resume(source);
        cancel(source);
        object::release(source);
    }
    wait(|| context.cancelled.load(Ordering::Acquire));
    flush(queue);
    block::set_runtime(0, 0);
    unsafe { object::release(queue) };
}
