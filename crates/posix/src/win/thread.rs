//! Threads.
//!
//! Every thread that comes here gets a [`Thread`], those `std` made included. A
//! `pthread_t` is the thread's id, which Windows does not reuse while a handle to the
//! thread is open, and one is until it has been joined or, detached, has ended.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::ffi::CStr;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CreateThread, ExitThread, GetCurrentProcess, GetCurrentProcessorNumber,
    GetCurrentThread, GetCurrentThreadId, GetCurrentThreadStackLimits, GetThreadDescription,
    INFINITE, ResumeThread, STACK_SIZE_PARAM_IS_A_RESERVATION, SetThreadAffinityMask,
    SetThreadDescription, SetThreadPriority, SwitchToThread, THREAD_PRIORITY_HIGHEST,
    THREAD_PRIORITY_NORMAL, WaitForMultipleObjects, WaitForSingleObject,
};

use super::errno::{Res, check, returning, status};
use super::lock::{Deferred, Held, Mutex, RwLock};
use super::*;

pub(crate) struct Thread {
    pub id: u32,
    pub handle: HANDLE,
    pub wake: Arc<super::poll::Event>,
    pub parker: super::sync::Parker,
    pub signals: super::signal::ThreadSignals,
    /// The lowest address of its stack, and the size.
    stack: (AtomicUsize, AtomicUsize),
    /// What it returned or passed to `pthread_exit`.
    result: AtomicUsize,
    detached: AtomicBool,
    cancelled: AtomicBool,
}

// SAFETY: a thread's handle may be used from any other.
unsafe impl Send for Thread {}
unsafe impl Sync for Thread {}

impl Drop for Thread {
    fn drop(&mut self) {
        // SAFETY: this record's own handle, closed once.
        unsafe { CloseHandle(self.handle) };
    }
}

impl Thread {
    fn new(id: u32, handle: HANDLE, mask: u64, detached: bool) -> Arc<Self> {
        Arc::new(Thread {
            id,
            handle,
            wake: Arc::default(),
            parker: Default::default(),
            signals: super::signal::ThreadSignals::new(mask),
            stack: Default::default(),
            result: AtomicUsize::new(0),
            detached: AtomicBool::new(detached),
            cancelled: AtomicBool::new(false),
        })
    }

    /// Notes the calling thread's own stack.
    fn note_stack(&self) {
        let (mut low, mut high) = (0, 0);
        // SAFETY: two writable addresses.
        unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
        self.stack.0.store(low, Ordering::Relaxed);
        self.stack.1.store(high - low, Ordering::Relaxed);
    }
}

static THREADS: RwLock<Option<HashMap<u32, Arc<Thread>>>> = RwLock::new(None);

fn with_threads<R>(f: impl FnOnce(&mut HashMap<u32, Arc<Thread>>) -> R) -> R {
    let mut threads = THREADS.write();
    f(threads.get_or_insert_default())
}

impl Thread {
    pub fn ended(&self) -> bool {
        // SAFETY: a handle the record keeps open, and no wait.
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }
}

/// Every thread that has a record.
pub(crate) fn all() -> Vec<Arc<Thread>> {
    with_threads(|threads| threads.values().cloned().collect())
}

/// Every such thread's id.
pub fn thread_ids() -> Vec<pid_t> {
    let threads = THREADS.read();
    threads
        .iter()
        .flat_map(HashMap::keys)
        .map(|&id| id as pid_t)
        .collect()
}

pub(crate) fn find(thread: pthread_t) -> Res<Arc<Thread>> {
    let id = u32::try_from(thread).map_err(|_| ESRCH)?;
    with_threads(|threads| threads.get(&id).cloned()).ok_or(ESRCH)
}

/// Ends with its thread, and takes the thread's record with it.
struct Ending(Arc<Thread>);

impl Drop for Ending {
    fn drop(&mut self) {
        run_destructors();
        if self.0.detached.load(Ordering::Acquire) {
            with_threads(|threads| threads.remove(&self.0.id));
        }
    }
}

thread_local! {
    static CURRENT: OnceCell<Ending> = const { OnceCell::new() };
    /// The same record, where a signal's handler can find it without the above being
    /// made, and after it is gone. [`STARTED`] keeps it.
    static RECORD: Cell<*const Thread> = const { Cell::new(std::ptr::null()) };
}

/// The calling thread's record, if it has one yet. Allocates nothing.
pub(crate) fn existing() -> Option<&'static Thread> {
    // SAFETY: `RECORD` is null or what `STARTED` keeps for as long as this thread runs.
    unsafe { RECORD.get().as_ref() }
}

/// The records of the threads that [`RECORD`] points to one for. A destructor that runs
/// after `CURRENT`'s may still ask who it is running on, so each stays until its thread
/// has ended, which is looked for as others start.
static STARTED: Mutex<Vec<Arc<Thread>>> = Mutex::new(Vec::new());

/// Has [`STARTED`] keep `thread`, and no longer what has ended.
fn keep(thread: &Arc<Thread>) {
    /// How many there are before the first look.
    const FEW: usize = 32;
    static LOOK_AT: AtomicUsize = AtomicUsize::new(FEW);
    let mut started = STARTED.lock();
    started.push(Arc::clone(thread));
    let mut ended = Vec::new();
    // As many again have to start before the next look, so that one costs little.
    if started.len() >= LOOK_AT.load(Ordering::Relaxed) {
        ended = started.extract_if(.., |thread| thread.ended()).collect();
        LOOK_AT.store((started.len() * 2).max(FEW), Ordering::Relaxed);
    }
    drop(started);
    for thread in ended.iter().filter(|t| t.detached.load(Ordering::Acquire)) {
        // One detached just as it ended is still there.
        forget(thread);
    }
}

/// Takes `thread` out of the table, unless its id is another's by now.
fn forget(thread: &Arc<Thread>) {
    with_threads(|threads| {
        if threads
            .get(&thread.id)
            .is_some_and(|t| Arc::ptr_eq(t, thread))
        {
            threads.remove(&thread.id);
        }
    });
}

fn adopt(thread: &Arc<Thread>) {
    thread.note_stack();
    keep(thread);
    RECORD.set(Arc::as_ptr(thread));
    let _ = CURRENT.try_with(|current| current.set(Ending(Arc::clone(thread))));
}

/// The calling thread's record, made if this is the first anyone has asked.
pub(crate) fn current() -> Arc<Thread> {
    if let Some(record) = existing() {
        // SAFETY: a pointer from an `Arc` that `STARTED` keeps while this thread runs.
        return unsafe {
            Arc::increment_strong_count(record);
            Arc::from_raw(record)
        };
    }
    // SAFETY: duplicates the pseudo-handle into a real one.
    let (id, handle) = unsafe {
        let mut handle = std::ptr::null_mut();
        let process = GetCurrentProcess();
        DuplicateHandle(
            process,
            GetCurrentThread(),
            process,
            &mut handle,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        );
        (GetCurrentThreadId(), handle)
    };
    // Nobody can join a thread this layer did not make.
    let blocked = super::process::inherited_signals()[0];
    let thread = Thread::new(id, handle, blocked, true);
    with_threads(|threads| threads.insert(id, Arc::clone(&thread)));
    adopt(&thread);
    thread
}

pub unsafe extern "C" fn gettid() -> pid_t {
    // SAFETY: no preconditions.
    unsafe { GetCurrentThreadId() as pid_t }
}

pub unsafe extern "C" fn pthread_self() -> pthread_t {
    current();
    unsafe { gettid() as pthread_t }
}

pub unsafe extern "C" fn pthread_equal(one: pthread_t, other: pthread_t) -> c_int {
    c_int::from(one == other)
}

pub const PTHREAD_INHERIT_SCHED: c_int = 0;
pub const PTHREAD_EXPLICIT_SCHED: c_int = 1;
pub const PTHREAD_SCOPE_SYSTEM: c_int = 0;
pub const PTHREAD_STACK_MIN: size_t = 16384;
/// glibc's, which programs are written against; Windows' own is 1 MiB.
const DEFAULT_STACK: usize = 8 << 20;
const DEFAULT_GUARD: usize = 4096;

#[repr(C, align(8))]
#[derive(Clone, Copy, Debug)]
pub struct pthread_attr_t {
    detached: c_int,
    inherit: c_int,
    policy: c_int,
    priority: c_int,
    guard: usize,
    /// The lowest address, or null for one to be made.
    stack: *mut c_void,
    size: usize,
    __size: [u64; 2],
}

pub unsafe extern "C" fn pthread_attr_init(attr: *mut pthread_attr_t) -> c_int {
    // SAFETY: the caller's object.
    unsafe {
        attr.write(pthread_attr_t {
            detached: PTHREAD_CREATE_JOINABLE,
            inherit: PTHREAD_INHERIT_SCHED,
            policy: SCHED_OTHER,
            priority: 0,
            guard: DEFAULT_GUARD,
            stack: std::ptr::null_mut(),
            size: DEFAULT_STACK,
            __size: [0; 2],
        })
    };
    0
}

pub unsafe extern "C" fn pthread_attr_destroy(_: *mut pthread_attr_t) -> c_int {
    0
}

/// The getters and setters that only move one member.
macro_rules! attributes {
    ($($get:ident, $set:ident, $field:ident: $type:ty, |$value:ident| $valid:expr;)*) => {
        $(
            pub unsafe extern "C" fn $get(attr: *const pthread_attr_t, out: *mut $type) -> c_int {
                // SAFETY: the caller's objects.
                unsafe { *out = (*attr).$field };
                0
            }

            pub unsafe extern "C" fn $set(attr: *mut pthread_attr_t, $value: $type) -> c_int {
                if !$valid {
                    return EINVAL;
                }
                // SAFETY: the caller's object.
                unsafe { (*attr).$field = $value };
                0
            }
        )*
    };
}

attributes! {
    pthread_attr_getdetachstate, pthread_attr_setdetachstate, detached: c_int,
        |value| matches!(value, PTHREAD_CREATE_JOINABLE | PTHREAD_CREATE_DETACHED);
    pthread_attr_getinheritsched, pthread_attr_setinheritsched, inherit: c_int,
        |value| matches!(value, PTHREAD_INHERIT_SCHED | PTHREAD_EXPLICIT_SCHED);
    pthread_attr_getschedpolicy, pthread_attr_setschedpolicy, policy: c_int,
        |value| matches!(value, SCHED_OTHER | SCHED_FIFO | SCHED_RR);
    pthread_attr_getguardsize, pthread_attr_setguardsize, guard: size_t, |_value| true;
    pthread_attr_getstacksize, pthread_attr_setstacksize, size: size_t,
        |value| (value >= PTHREAD_STACK_MIN);
}

pub unsafe extern "C" fn pthread_attr_getschedparam(
    attr: *const pthread_attr_t,
    out: *mut sched_param,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe { (*out).sched_priority = (*attr).priority };
    0
}

pub unsafe extern "C" fn pthread_attr_setschedparam(
    attr: *mut pthread_attr_t,
    param: *const sched_param,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe { (*attr).priority = (*param).sched_priority };
    0
}

pub unsafe extern "C" fn pthread_attr_getscope(_: *const pthread_attr_t, out: *mut c_int) -> c_int {
    // SAFETY: the caller's object.
    unsafe { *out = PTHREAD_SCOPE_SYSTEM };
    0
}

pub unsafe extern "C" fn pthread_attr_getstack(
    attr: *const pthread_attr_t,
    stack: *mut *mut c_void,
    size: *mut size_t,
) -> c_int {
    // SAFETY: the caller's objects.
    unsafe {
        *stack = (*attr).stack;
        *size = (*attr).size;
    }
    0
}

pub unsafe extern "C" fn pthread_attr_setstack(
    attr: *mut pthread_attr_t,
    stack: *mut c_void,
    size: size_t,
) -> c_int {
    if size < PTHREAD_STACK_MIN {
        return EINVAL;
    }
    // SAFETY: the caller's object.
    unsafe {
        (*attr).stack = stack;
        (*attr).size = size;
    }
    0
}

pub unsafe extern "C" fn pthread_getattr_np(thread: pthread_t, attr: *mut pthread_attr_t) -> c_int {
    match find(thread) {
        Ok(thread) => {
            // SAFETY: the caller's object, initialized first.
            unsafe {
                pthread_attr_init(attr);
                (*attr).stack = thread.stack.0.load(Ordering::Relaxed) as *mut c_void;
                (*attr).size = thread.stack.1.load(Ordering::Relaxed);
                (*attr).detached = c_int::from(thread.detached.load(Ordering::Relaxed));
            }
            0
        }
        Err(errno) => errno,
    }
}

struct Start {
    routine: extern "C" fn(*mut c_void) -> *mut c_void,
    argument: *mut c_void,
    thread: Arc<Thread>,
}

unsafe extern "system" fn begin(start: *mut c_void) -> u32 {
    // SAFETY: the box `pthread_create` gave this thread.
    let start = unsafe { Box::from_raw(start.cast::<Start>()) };
    let Start {
        routine,
        argument,
        thread,
    } = *start;
    adopt(&thread);
    let result = routine(argument);
    finish(&thread, result);
    0
}

fn finish(thread: &Thread, result: *mut c_void) {
    // Here and not as `CURRENT` goes, which is under the loader's lock.
    run_destructors();
    thread.result.store(result as usize, Ordering::Release);
}

/// FIXME (ACCURACY): Windows starts a thread only on a stack of its own, so one given
/// by address lends the thread its size and nothing else.
pub unsafe extern "C" fn pthread_create(
    out: *mut pthread_t,
    attr: *const pthread_attr_t,
    routine: extern "C" fn(*mut c_void) -> *mut c_void,
    argument: *mut c_void,
) -> c_int {
    // SAFETY: the caller's objects; the attributes may be null.
    let attr = unsafe { attr.as_ref() };
    let size = attr.map_or(DEFAULT_STACK, |attr| attr.size);
    let detached = attr.is_some_and(|attr| attr.detached == PTHREAD_CREATE_DETACHED);
    let slot: Box<std::mem::MaybeUninit<Start>> = Box::new_uninit();
    let slot = Box::into_raw(slot);
    let mut id = 0;
    // SAFETY: a thread that waits to be resumed, by when `slot` is filled in.
    unsafe {
        let handle = CreateThread(
            std::ptr::null(),
            size,
            Some(begin),
            slot.cast(),
            CREATE_SUSPENDED | STACK_SIZE_PARAM_IS_A_RESERVATION,
            &mut id,
        );
        if handle.is_null() {
            drop(Box::from_raw(slot));
            return EAGAIN;
        }
        let thread = Thread::new(id, handle, current().signals.mask(), detached);
        (*slot).write(Start {
            routine,
            argument,
            thread: Arc::clone(&thread),
        });
        with_threads(|threads| threads.insert(id, Arc::clone(&thread)));
        *out = pthread_t::from(id);
        ResumeThread(handle);
    }
    0
}

type Cleanup = (unsafe extern "C" fn(*mut c_void), *mut c_void);

thread_local! {
    static CLEANUPS: std::cell::RefCell<Vec<Cleanup>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `body` as between `pthread_cleanup_push(cleanup, arg)` and
/// `pthread_cleanup_pop(0)`, which are macros of C's.
///
/// # Safety
/// `cleanup` must be fit to be called with `arg` if `body` ends the thread.
pub unsafe fn with_cleanup(
    body: unsafe extern "C" fn(),
    cleanup: unsafe extern "C" fn(*mut c_void),
    arg: *mut c_void,
) {
    let before = CLEANUPS.with_borrow_mut(|cleanups| {
        cleanups.push((cleanup, arg));
        cleanups.len() - 1
    });
    // SAFETY: the caller's promise.
    unsafe { body() };
    CLEANUPS.with_borrow_mut(|cleanups| cleanups.truncate(before));
}

pub unsafe extern "C" fn pthread_getconcurrency() -> c_int {
    CONCURRENCY.load(Ordering::Relaxed)
}

/// A hint, which is kept and means nothing here, as in glibc.
pub unsafe extern "C" fn pthread_setconcurrency(level: c_int) -> c_int {
    if level < 0 {
        return EINVAL;
    }
    CONCURRENCY.store(level, Ordering::Relaxed);
    0
}

static CONCURRENCY: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

pub unsafe extern "C" fn pthread_exit(result: *mut c_void) -> ! {
    while let Some((cleanup, arg)) = CLEANUPS.with_borrow_mut(Vec::pop) {
        // SAFETY: what `with_cleanup` was promised.
        unsafe { cleanup(arg) };
    }
    finish(&current(), result);
    // SAFETY: ends this thread, whose Rust frames POSIX makes the caller answer for.
    unsafe { ExitThread(0) }
}

pub unsafe extern "C" fn pthread_join(thread: pthread_t, out: *mut *mut c_void) -> c_int {
    let thread = match find(thread) {
        Ok(thread) => thread,
        Err(errno) => return errno,
    };
    if thread.id as pid_t == unsafe { gettid() } {
        return EDEADLK;
    }
    if thread.detached.swap(true, Ordering::AcqRel) {
        return EINVAL;
    }
    let me = current();
    let deferred = Deferred::new();
    loop {
        super::signal::deliver_pending();
        let either = [thread.handle, me.wake.0];
        // SAFETY: handles these records keep open.
        if unsafe { WaitForMultipleObjects(2, either.as_ptr(), 0, INFINITE) } != WAIT_OBJECT_0 + 1 {
            break;
        }
    }
    drop(deferred);
    with_threads(|threads| threads.remove(&thread.id));
    // SAFETY: the caller's object, or null.
    if let Some(out) = unsafe { out.as_mut() } {
        *out = thread.result.load(Ordering::Acquire) as *mut c_void;
    }
    0
}

pub unsafe extern "C" fn pthread_detach(thread: pthread_t) -> c_int {
    let thread = match find(thread) {
        Ok(thread) => thread,
        Err(errno) => return errno,
    };
    if thread.detached.swap(true, Ordering::AcqRel) {
        return EINVAL;
    }
    // It may have ended already, and then nothing else forgets it.
    if thread.ended() {
        with_threads(|threads| threads.remove(&thread.id));
    }
    0
}

pub const PTHREAD_CANCELED: *mut c_void = usize::MAX as *mut c_void;
const CANCEL_DISABLE: c_int = 1;

thread_local! {
    static CANCEL_STATE: Cell<c_int> = const { Cell::new(0) };
    static CANCEL_TYPE: Cell<c_int> = const { Cell::new(0) };
}

/// FIXME (ACCURACY): a thread notices a request only in `pthread_testcancel`, and not
/// in the calls POSIX makes cancellation points.
pub unsafe extern "C" fn pthread_cancel(thread: pthread_t) -> c_int {
    match find(thread) {
        Ok(thread) => {
            thread.cancelled.store(true, Ordering::Release);
            0
        }
        Err(errno) => errno,
    }
}

pub unsafe extern "C" fn pthread_testcancel() {
    if CANCEL_STATE.get() != CANCEL_DISABLE && current().cancelled.load(Ordering::Acquire) {
        // SAFETY: what the caller asked for.
        unsafe { pthread_exit(PTHREAD_CANCELED) }
    }
}

fn change(cell: &'static std::thread::LocalKey<Cell<c_int>>, to: c_int, was: *mut c_int) -> c_int {
    if !matches!(to, 0 | 1) {
        return EINVAL;
    }
    let before = cell.replace(to);
    // SAFETY: the caller's object, or null.
    if let Some(was) = unsafe { was.as_mut() } {
        *was = before;
    }
    0
}

pub unsafe extern "C" fn pthread_setcancelstate(state: c_int, was: *mut c_int) -> c_int {
    change(&CANCEL_STATE, state, was)
}

pub unsafe extern "C" fn pthread_setcanceltype(kind: c_int, was: *mut c_int) -> c_int {
    change(&CANCEL_TYPE, kind, was)
}

/// Longer than Linux's, whose limit is only the kernel's own buffer.
const NAME_MAX: usize = 64;

pub unsafe extern "C" fn pthread_setname_np(thread: pthread_t, name: *const c_char) -> c_int {
    // SAFETY: the caller's NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
    if name.len() >= NAME_MAX {
        return ERANGE;
    }
    match find(thread) {
        Ok(thread) => {
            let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
            // SAFETY: a NUL-terminated name and a live handle.
            unsafe { SetThreadDescription(thread.handle, name.as_ptr()) };
            0
        }
        Err(errno) => errno,
    }
}

pub unsafe extern "C" fn pthread_getname_np(
    thread: pthread_t,
    out: *mut c_char,
    size: size_t,
) -> c_int {
    let result = find(thread).and_then(|thread| {
        let mut name = std::ptr::null_mut();
        // SAFETY: a writable pointer, to a string this then owns and frees.
        unsafe {
            if GetThreadDescription(thread.handle, &mut name) < 0 {
                return super::path::copy_out(b"", out, size);
            }
            let len = (0..).take_while(|&i| *name.add(i) != 0).count();
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
            windows_sys::Win32::Foundation::LocalFree(name.cast());
            super::path::copy_out(text.as_bytes(), out, size)
        }
    });
    result.err().unwrap_or(0)
}

/// Linux's limit.
const KEYS: usize = 1024;
const DESTRUCTOR_PASSES: usize = 4;

type Destructor = unsafe extern "C" fn(*mut c_void);

/// A key's generation, odd while it is in use, and what it does with values.
static KEY_TABLE: [(AtomicU64, Mutex<Option<Destructor>>); KEYS] =
    [const { (AtomicU64::new(0), Mutex::new(None)) }; KEYS];

thread_local! {
    /// Each key's value, and the generation that set it. Not dropped by itself, as that
    /// could come before `CURRENT` is and its destructors run.
    static VALUES: RefCell<ManuallyDrop<Vec<(u64, *mut c_void)>>> =
        const { RefCell::new(ManuallyDrop::new(Vec::new())) };
}

fn destructor(key: usize) -> Held<std::sync::MutexGuard<'static, Option<Destructor>>> {
    KEY_TABLE[key].1.lock()
}

pub unsafe extern "C" fn pthread_key_create(
    out: *mut pthread_key_t,
    destroy: Option<Destructor>,
) -> c_int {
    for (key, (generation, _)) in KEY_TABLE.iter().enumerate() {
        let mut slot = destructor(key);
        let now = generation.load(Ordering::Acquire);
        if now % 2 == 0 {
            *slot = destroy;
            generation.store(now + 1, Ordering::Release);
            // SAFETY: the caller's object.
            unsafe { *out = key as pthread_key_t };
            return 0;
        }
    }
    EAGAIN
}

fn key_generation(key: pthread_key_t) -> Option<u64> {
    let generation = KEY_TABLE.get(key as usize)?.0.load(Ordering::Acquire);
    (generation % 2 == 1).then_some(generation)
}

pub unsafe extern "C" fn pthread_key_delete(key: pthread_key_t) -> c_int {
    let Some(entry) = KEY_TABLE.get(key as usize) else {
        return EINVAL;
    };
    let mut slot = destructor(key as usize);
    if key_generation(key).is_none() {
        return EINVAL;
    }
    *slot = None;
    entry.0.fetch_add(1, Ordering::AcqRel);
    0
}

pub unsafe extern "C" fn pthread_getspecific(key: pthread_key_t) -> *mut c_void {
    let Some(generation) = key_generation(key) else {
        return std::ptr::null_mut();
    };
    VALUES.with_borrow(|values| match values.get(key as usize) {
        Some(&(set, value)) if set == generation => value,
        _ => std::ptr::null_mut(),
    })
}

pub unsafe extern "C" fn pthread_setspecific(key: pthread_key_t, value: *const c_void) -> c_int {
    let Some(generation) = key_generation(key) else {
        return EINVAL;
    };
    // So that this thread's end runs the destructor.
    current();
    VALUES.with_borrow_mut(|values| {
        if values.len() <= key as usize {
            values.resize(key as usize + 1, (0, std::ptr::null_mut()));
        }
        values[key as usize] = (generation, value.cast_mut());
    });
    0
}

fn run_destructors() {
    for _ in 0..DESTRUCTOR_PASSES {
        let mut ran = false;
        for key in 0..VALUES.with_borrow(|values| values.len()) {
            let (generation, value) = VALUES.with_borrow_mut(|values| {
                let (generation, value) = &mut values[key];
                (*generation, std::mem::replace(value, std::ptr::null_mut()))
            });
            if value.is_null() || key_generation(key as pthread_key_t) != Some(generation) {
                continue;
            }
            let destroy = *destructor(key);
            if let Some(destroy) = destroy {
                // SAFETY: the value this key's owner set, given to its destructor.
                unsafe { destroy(value) };
                ran = true;
            }
        }
        if !ran {
            break;
        }
    }
    drop(VALUES.with_borrow_mut(|values| std::mem::take(&mut **values)));
}

/// There is no `fork` for a handler to run around.
pub unsafe extern "C" fn pthread_atfork(
    _: Option<unsafe extern "C" fn()>,
    _: Option<unsafe extern "C" fn()>,
    _: Option<unsafe extern "C" fn()>,
) -> c_int {
    0
}

pub unsafe extern "C" fn sched_yield() -> c_int {
    // SAFETY: no preconditions.
    unsafe { SwitchToThread() };
    // A thread that spins on this is seldom found anywhere it could be interrupted.
    if super::signal::pending_here() {
        super::signal::deliver_pending();
    }
    0
}

pub unsafe extern "C" fn sched_getcpu() -> c_int {
    // SAFETY: no preconditions.
    unsafe { GetCurrentProcessorNumber() as c_int }
}

const PRIORITIES: std::ops::RangeInclusive<c_int> = 1..=99;

fn priorities(policy: c_int) -> Res<std::ops::RangeInclusive<c_int>> {
    match policy {
        SCHED_OTHER => Ok(0..=0),
        SCHED_FIFO | SCHED_RR => Ok(PRIORITIES),
        _ => Err(EINVAL),
    }
}

pub unsafe extern "C" fn sched_get_priority_max(policy: c_int) -> c_int {
    returning(priorities(policy).map(|range| *range.end()), -1)
}

pub unsafe extern "C" fn sched_get_priority_min(policy: c_int) -> c_int {
    returning(priorities(policy).map(|range| *range.start()), -1)
}

pub unsafe extern "C" fn pthread_getschedparam(
    thread: pthread_t,
    policy: *mut c_int,
    param: *mut sched_param,
) -> c_int {
    match find(thread) {
        Ok(_) => {
            // SAFETY: the caller's objects.
            unsafe {
                *policy = SCHED_OTHER;
                (*param).sched_priority = 0;
            }
            0
        }
        Err(errno) => errno,
    }
}

pub unsafe extern "C" fn pthread_setschedparam(
    thread: pthread_t,
    policy: c_int,
    param: *const sched_param,
) -> c_int {
    let result = find(thread).and_then(|thread| {
        // SAFETY: the caller's object.
        let priority = unsafe { (*param).sched_priority };
        if !priorities(policy)?.contains(&priority) {
            return Err(EINVAL);
        }
        let priority = match policy {
            SCHED_OTHER => THREAD_PRIORITY_NORMAL,
            _ => THREAD_PRIORITY_HIGHEST,
        };
        // SAFETY: a live handle.
        check(unsafe { SetThreadPriority(thread.handle, priority) })
    });
    result.err().unwrap_or(0)
}

/// The processors there are, of the first group.
pub(crate) fn processors() -> (usize, u64) {
    let mut info = SYSTEM_INFO::default();
    // SAFETY: a writable structure.
    unsafe { GetSystemInfo(&mut info) };
    (
        info.dwNumberOfProcessors as usize,
        info.dwActiveProcessorMask as u64,
    )
}

pub unsafe extern "C" fn sched_getaffinity(_: pid_t, size: size_t, out: *mut cpu_set_t) -> c_int {
    if size < size_of::<cpu_set_t>() {
        return status(Err(EINVAL));
    }
    // SAFETY: the caller's object.
    unsafe {
        (*out).bits = [0; 16];
        (*out).bits[0] = processors().1;
    }
    0
}

pub unsafe extern "C" fn sched_setaffinity(
    thread: pid_t,
    size: size_t,
    set: *const cpu_set_t,
) -> c_int {
    let result = (|| {
        if size < size_of::<cpu_set_t>() {
            return Err(EINVAL);
        }
        let thread = match thread {
            0 => current(),
            id => find(id as pthread_t)?,
        };
        // SAFETY: the caller's object and a live handle.
        unsafe {
            let mask = (*set).bits[0] & processors().1;
            if mask == 0 || SetThreadAffinityMask(thread.handle, mask as usize) == 0 {
                return Err(EINVAL);
            }
        }
        Ok(())
    })();
    status(result)
}

pub fn CPU_SET(cpu: usize, set: &mut cpu_set_t) {
    if let Some(word) = set.bits.get_mut(cpu / 64) {
        *word |= 1 << (cpu % 64);
    }
}

pub fn CPU_ISSET(cpu: usize, set: &cpu_set_t) -> bool {
    set.bits
        .get(cpu / 64)
        .is_some_and(|word| word >> (cpu % 64) & 1 != 0)
}

pub fn CPU_ZERO(set: &mut cpu_set_t) {
    set.bits = [0; 16];
}
