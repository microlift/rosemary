//! Workqueues: the kernel-managed thread pool libdispatch runs on
//! (`workq_open`, `workq_kernreturn`), after xnu's `pthread_workqueue.c` and
//! libpthread's `kern/kern_support.c`.
//!
//! Each workqueue thread is a host thread with its own vCPU. A thread that
//! returns from its work item parks on the host until a request needs it,
//! then re-enters libpthread's `start_wqthread` with `WQ_FLAG_THREAD_REUSE`.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use machish::memory::Prot;

use crate::hvf::sys;
use crate::kernel::{Kernel, Process, PthreadLayout, Stop};
use crate::kevent::{KEVENT_QOS_SIZE, MANAGER_BUCKET, WQ_KEVENT_LIST_LEN};
use crate::space::{ANYWHERE_MIN, Backing};
use crate::syscall::{Args, SysResult, copy_in};

/// `workq_kernreturn` operations. Some share bits, so match whole values.
const WQOPS_THREAD_RETURN: i32 = 0x004;
const WQOPS_QUEUE_NEWSPISUPP: i32 = 0x010;
const WQOPS_QUEUE_REQTHREADS: i32 = 0x020;
const WQOPS_QUEUE_REQTHREADS2: i32 = 0x030;
const WQOPS_THREAD_KEVENT_RETURN: i32 = 0x040;
const WQOPS_SET_EVENT_MANAGER_PRIORITY: i32 = 0x080;
const WQOPS_THREAD_WORKLOOP_RETURN: i32 = 0x100;
const WQOPS_SHOULD_NARROW: i32 = 0x200;
const WQOPS_SETUP_DISPATCH: i32 = 0x400;

/// Upcall flags passed to `start_wqthread` in x4.
const WQ_FLAG_THREAD_PRIO_MASK: u64 = 0x0000_0fff;
const WQ_FLAG_THREAD_PRIO_QOS: u64 = 0x0000_4000;
const WQ_FLAG_THREAD_PRIO_SCHED: u64 = 0x0000_8000;
const WQ_FLAG_THREAD_OVERCOMMIT: u64 = 0x0001_0000;
const WQ_FLAG_THREAD_REUSE: u64 = 0x0002_0000;
const WQ_FLAG_THREAD_NEWSPI: u64 = 0x0004_0000;
const WQ_FLAG_THREAD_KEVENT: u64 = 0x0008_0000;
const WQ_FLAG_THREAD_EVENT_MANAGER: u64 = 0x0010_0000;
const WQ_FLAG_THREAD_TSD_BASE_SET: u64 = 0x0020_0000;
const WQ_FLAG_THREAD_WORKLOOP: u64 = 0x0040_0000;

/// `WQ_EXIT_THREAD_NKEVENT`: an upcall with this event count makes
/// libpthread end the thread.
const WQ_EXIT_THREAD_NKEVENT: u64 = u64::MAX;
/// How long a thread stays parked before it ends (`wq_reduce_pool_window`).
const WQ_REDUCE_POOL_WINDOW: Duration = Duration::from_secs(5);

/// `pthread_priority_t`: QoS is one bit, `1 << (thread_qos - 1)`, at bit 8.
const PTHREAD_PRIORITY_QOS_CLASS_SHIFT: u32 = 8;
const PTHREAD_PRIORITY_QOS_CLASS_MASK: u64 = 0x003f_ff00;
const PTHREAD_PRIORITY_OVERCOMMIT_FLAG: u64 = 0x8000_0000;
/// The priority is a scheduler priority in the low byte, not a QoS.
const PTHREAD_PRIORITY_SCHED_PRI_FLAG: u64 = 0x2000_0000;
const PTHREAD_PRIORITY_SCHED_PRI_MASK: u64 = 0xff;
/// Base scheduler priority of each `thread_qos_t`, for comparing a QoS
/// against a scheduler priority as xnu does.
const THREAD_QOS_BASE_PRIORITY: [u64; 7] = [0, 4, 4, 20, 31, 37, 47];
const THREAD_QOS_UTILITY: usize = 3;
/// xnu's default event manager priority: utility's scheduler priority.
const DEFAULT_EVENT_MANAGER_PRIORITY: u64 =
    PTHREAD_PRIORITY_SCHED_PRI_FLAG | THREAD_QOS_BASE_PRIORITY[THREAD_QOS_UTILITY];
/// `THREAD_QOS_LEGACY`, what an unspecified request runs at.
const THREAD_QOS_LEGACY: u64 = 4;

/// `struct workq_dispatch_config`, packed.
const WORKQ_DISPATCH_CONFIG_SIZE: usize = 24;
const WORKQ_DISPATCH_MIN_SUPPORTED_VERSION: u32 = 1;
const WORKQ_DISPATCH_CONFIG_VERSION: u32 = 2;
const WORKQ_DISPATCH_SUPPORTED_FLAGS: u32 = 0;

/// Stack layout of a workqueue thread (`workq_create_threadstack`): a guard
/// page, the stack, then `pthread_t` 12 KiB above the stack's top.
const PTH_DEFAULT_STACKSIZE: u64 = 512 * 1024;
const PTHREAD_T_OFFSET: u64 = 12 * 1024;
use crate::arm::USER_PAGE_SIZE as GUEST_PAGE_SIZE;
const STACK_ALIGN: u64 = 16;

/// What a workqueue thread is asked to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Service {
    /// Run libdispatch's root queues.
    Item,
    /// Service this workqueue kqueue bucket's events.
    Kevent(usize),
    /// Service this workloop.
    Workloop(u64),
}

#[derive(Clone, Copy, Debug)]
struct Request {
    /// `thread_qos_t`.
    qos: u64,
    overcommit: bool,
    service: Service,
}

impl Request {
    fn from_priority(pp: u64) -> Self {
        let bits = (pp & PTHREAD_PRIORITY_QOS_CLASS_MASK) >> PTHREAD_PRIORITY_QOS_CLASS_SHIFT;
        let qos = if bits == 0 {
            THREAD_QOS_LEGACY
        } else {
            u64::from(bits.trailing_zeros()) + 1
        };
        Request {
            qos,
            overcommit: pp & PTHREAD_PRIORITY_OVERCOMMIT_FLAG != 0,
            service: Service::Item,
        }
    }

    /// Whether it counts against the constrained concurrency limit.
    fn constrained(&self) -> bool {
        !self.overcommit && self.service == Service::Item
    }
}

/// The scheduler priority `pp` stands for.
fn sched_priority(pp: u64) -> u64 {
    if pp & PTHREAD_PRIORITY_SCHED_PRI_FLAG != 0 {
        pp & PTHREAD_PRIORITY_SCHED_PRI_MASK
    } else {
        THREAD_QOS_BASE_PRIORITY[Request::from_priority(pp).qos as usize]
    }
}

/// A thread parked in `WQOPS_THREAD_RETURN`.
struct Parked {
    kport: u32,
    wake: Arc<Condvar>,
    /// What it was granted and has yet to wake for.
    granted: Option<Request>,
}

struct State {
    open: bool,
    /// Requested and not yet granted a thread.
    pending: VecDeque<Request>,
    /// In the order they parked.
    parked: Vec<Parked>,
    /// Threads running a constrained (non-overcommit) item and not blocked.
    constrained_running: usize,
    event_manager_priority: u64,
}

impl Default for State {
    fn default() -> Self {
        State {
            open: false,
            pending: VecDeque::new(),
            parked: Vec::new(),
            constrained_running: 0,
            event_manager_priority: DEFAULT_EVENT_MANAGER_PRIORITY,
        }
    }
}

/// The process's workqueue.
pub struct Workqueue {
    state: Mutex<State>,
    /// How many constrained items may run at once: one per CPU, as xnu allows.
    constrained_limit: usize,
}

impl Default for Workqueue {
    fn default() -> Self {
        Workqueue {
            state: Mutex::default(),
            constrained_limit: std::thread::available_parallelism().map_or(1, |n| n.get()),
        }
    }
}

/// A workqueue thread's memory and port, fixed for its lifetime.
#[derive(Clone, Copy)]
pub struct WorkqThread {
    pthread: u64,
    stack_bottom: u64,
    kport: u32,
    /// The item it runs, while it runs one.
    item: Option<Request>,
    /// The QoS of the last item it ran, which it keeps while parked.
    qos: u64,
    /// Whether it has entered `start_wqthread` yet.
    started: bool,
}

unsafe extern "C" {
    fn mach_thread_self() -> u32;
}

thread_local! {
    /// What this thread parks on.
    static WAKE: Arc<Condvar> = Arc::new(Condvar::new());
}

impl Workqueue {
    /// Forget every request and setting, as exec leaves a process no workqueue.
    pub fn reset(&self) {
        *self.lock() = State::default();
    }

    /// Wake every parked thread, to see that it is ending.
    pub fn wake_all(&self) {
        for thread in &self.lock().parked {
            thread.wake.notify_one();
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Grant pending requests that may run now, each to the thread parked
    /// last, as xnu does: its state is the warmest, and those a lighter load
    /// leaves over stay parked and end. Returns the requests no parked
    /// thread will take, each needing a new thread.
    ///
    /// FIXME (ACCURACY): one FIFO for every QoS. xnu serves higher QoS
    /// first and limits constrained concurrency per QoS bucket.
    fn grant(&self, state: &mut State) -> Vec<Request> {
        let mut spawn = Vec::new();
        while let Some(&request) = state.pending.front() {
            if request.constrained() {
                if state.constrained_running >= self.constrained_limit {
                    break;
                }
                state.constrained_running += 1;
            }
            state.pending.pop_front();
            let mut parked = state.parked.iter_mut().rev();
            match parked.find(|t| t.granted.is_none()) {
                Some(thread) => {
                    thread.granted = Some(request);
                    thread.wake.notify_one();
                }
                None => spawn.push(request),
            }
        }
        spawn
    }
}

/// Ask for a thread to service a workqueue kqueue bucket. Kevent threads
/// run outside the constrained limit, as xnu makes them overcommit, and
/// jump ahead of queued work.
pub(crate) fn request_kevent_thread(process: &Arc<Process>, bucket: usize) {
    request_service(
        process,
        Request {
            qos: bucket as u64,
            overcommit: bucket != MANAGER_BUCKET,
            service: Service::Kevent(bucket),
        },
    );
}

/// Ask for a thread to service workloop `id` at priority `pp`.
pub(crate) fn request_workloop_thread(process: &Arc<Process>, id: u64, pp: u64) {
    request_service(
        process,
        Request {
            service: Service::Workloop(id),
            ..Request::from_priority(pp)
        },
    );
}

fn request_service(process: &Arc<Process>, request: Request) {
    let spawn = {
        let mut state = process.workq.lock();
        // Asked for by a watcher of the image exec replaced.
        if !state.open {
            return;
        }
        state.pending.push_front(request);
        process.workq.grant(&mut state)
    };
    spawn_all(process, spawn);
}

fn spawn_all(process: &Arc<Process>, requests: Vec<Request>) {
    for request in requests {
        let process = process.clone();
        let spawned = std::thread::Builder::new()
            .name("guest workqueue thread".into())
            .spawn(move || worker(process, request));
        if let Err(e) = spawned {
            // FIXME (ACCURACY): xnu leaves the request pending and retries.
            eprintln!("[hv] could not start a workqueue thread: {e}");
        }
    }
}

fn worker(process: Arc<Process>, request: Request) {
    let mut k = match Kernel::new_thread(process.clone()) {
        Ok(k) => k,
        Err(e) => {
            // As for a stack: the request cannot be served or given back.
            crate::process::crash(&process, &format!("no workqueue thread: {e:?}"));
            return;
        }
    };
    let layout = *k.process.pthread.lock().unwrap();
    let Some(thread) = allocate_thread(&k, &layout) else {
        let why = "no room for a workqueue thread's stack".to_string();
        crate::process::end_thread(&mut k, Stop::Crashed(why));
        return;
    };
    k.workq = Some(thread);
    if !start_item(&mut k, request) {
        park_and_run(&mut k);
    }
    let stop = k.run();
    crate::process::end_thread(&mut k, stop);
}

/// Map a new workqueue thread's guard page, stack and `pthread_t`.
fn allocate_thread(k: &Kernel, layout: &PthreadLayout) -> Option<WorkqThread> {
    let guard = GUEST_PAGE_SIZE;
    let pthread_area =
        (u64::from(layout.pthread_size) + PTHREAD_T_OFFSET).next_multiple_of(GUEST_PAGE_SIZE);
    let total = guard + PTH_DEFAULT_STACKSIZE + pthread_area;
    let mut space = k.space();
    let base = space.find_free(total, GUEST_PAGE_SIZE, ANYWHERE_MIN)?;
    space.insert(base, guard, Prot::NONE, Backing::Anon);
    space.insert(base + guard, total - guard, Prot::RW, Backing::Anon);
    // SAFETY: returns a send right to this host thread, which runs the guest thread.
    let kport = unsafe { mach_thread_self() };
    Some(WorkqThread {
        pthread: base + guard + PTH_DEFAULT_STACKSIZE + PTHREAD_T_OFFSET,
        stack_bottom: base + guard,
        kport,
        item: None,
        qos: THREAD_QOS_LEGACY,
        started: false,
    })
}

/// Enter `start_wqthread` to run `request`, as `workq_setup_thread` does.
/// A kevent request whose bucket has no events left is dropped, returning false.
fn start_item(k: &mut Kernel, request: Request) -> bool {
    let mut thread = k.workq.expect("a workqueue thread");
    let mut flags = WQ_FLAG_THREAD_NEWSPI;
    let (mut kevent_list, mut nkevents, mut stack_top) = (0, 0, thread.pthread);
    let list = thread.pthread - (WQ_KEVENT_LIST_LEN * KEVENT_QOS_SIZE) as u64;
    if let Service::Workloop(id) = request.service {
        let Some(delivery) = crate::workloop::deliver(k, id, list, thread.kport) else {
            return false;
        };
        kevent_list = delivery.kevent_list;
        nkevents = delivery.count as u64;
        stack_top = delivery.data_top;
        flags |= WQ_FLAG_THREAD_KEVENT | WQ_FLAG_THREAD_WORKLOOP;
        flags |= WQ_FLAG_THREAD_PRIO_QOS | request.qos;
    } else if let Service::Kevent(bucket) = request.service {
        let Some(delivery) = crate::kevent::deliver(k, bucket, list) else {
            return false;
        };
        kevent_list = delivery.kevent_list;
        nkevents = delivery.count as u64;
        // The stack starts below whatever received messages took of the data buffer.
        stack_top = delivery.data_top;
        flags |= WQ_FLAG_THREAD_KEVENT;
        if bucket == MANAGER_BUCKET {
            flags |= WQ_FLAG_THREAD_EVENT_MANAGER;
            let pp = k.process.workq.lock().event_manager_priority;
            flags |= if pp & PTHREAD_PRIORITY_SCHED_PRI_FLAG != 0 {
                WQ_FLAG_THREAD_PRIO_SCHED | (pp & WQ_FLAG_THREAD_PRIO_MASK)
            } else {
                WQ_FLAG_THREAD_PRIO_QOS | Request::from_priority(pp).qos
            };
        } else {
            flags |= WQ_FLAG_THREAD_PRIO_QOS | request.qos;
        }
    } else {
        flags |= WQ_FLAG_THREAD_PRIO_QOS | request.qos;
    }
    if nkevents != 0 {
        crate::syscall::refresh_host_copies(k);
    }
    thread.item = Some(request);
    thread.qos = request.qos;
    k.workq = Some(thread);
    if request.overcommit {
        flags |= WQ_FLAG_THREAD_OVERCOMMIT;
    }
    upcall(k, flags, kevent_list, nkevents, stack_top);
    true
}

/// Have a thread parked too long end itself, as `workq_unpark_for_death_and_unlock` does.
fn start_exit(k: &mut Kernel) {
    let thread = k.workq.expect("a workqueue thread");
    let flags = WQ_FLAG_THREAD_NEWSPI | WQ_FLAG_THREAD_PRIO_QOS | thread.qos;
    upcall(k, flags, 0, WQ_EXIT_THREAD_NKEVENT, thread.pthread);
}

/// Enter `start_wqthread(self, kport, stackaddr, keventlist, upcall_flags, nkevents)`.
fn upcall(k: &mut Kernel, mut flags: u64, kevent_list: u64, nkevents: u64, stack_top: u64) {
    let layout = *k.process.pthread.lock().unwrap();
    let thread = k.workq.as_mut().expect("a workqueue thread");
    if thread.started {
        flags |= WQ_FLAG_THREAD_REUSE;
    } else if layout.tsd_offset != 0 {
        flags |= WQ_FLAG_THREAD_TSD_BASE_SET;
    }
    thread.started = true;
    let thread = *thread;
    if flags & WQ_FLAG_THREAD_TSD_BASE_SET != 0 {
        k.vcpu.set_sys(
            sys::TPIDRRO_EL0,
            thread.pthread + u64::from(layout.tsd_offset),
        );
    }
    let args = [
        thread.pthread,
        u64::from(thread.kport),
        thread.stack_bottom,
        kevent_list,
        flags,
        nkevents,
    ];
    k.enter_user(layout.wq_thread, stack_top & !(STACK_ALIGN - 1), &args);
}

/// `workq_open()`.
pub(crate) fn open(k: &mut Kernel) -> SysResult {
    if k.process.pthread.lock().unwrap().wq_thread == 0 {
        return Err(libc::EINVAL);
    }
    k.process.workq.lock().open = true;
    Ok((0, 0))
}

/// `workq_kernreturn(op, arg2, arg3, arg4)`. `None` means the thread was
/// sent to new work and its registers already hold the new state.
pub(crate) fn kernreturn(k: &mut Kernel, a: &Args) -> Option<SysResult> {
    let (op, arg2, arg3) = (a.int(0), a.x[1], a.int(2));
    let result = match op {
        WQOPS_SETUP_DISPATCH => setup_dispatch(k, arg2, arg3),
        WQOPS_QUEUE_NEWSPISUPP => Ok((0, 0)),
        // (op, NULL, count, priority)
        WQOPS_QUEUE_REQTHREADS | WQOPS_QUEUE_REQTHREADS2 => {
            request_threads(k, arg3 as u64, a.int(3))
        }
        // (op, NULL, priority, 0); xnu only ever raises it.
        WQOPS_SET_EVENT_MANAGER_PRIORITY => {
            let pp = arg3 as u32 as u64;
            let mut state = k.process.workq.lock();
            if sched_priority(pp) > sched_priority(state.event_manager_priority) {
                state.event_manager_priority = pp;
            }
            Ok((0, 0))
        }
        WQOPS_SHOULD_NARROW => should_narrow(k),
        WQOPS_THREAD_RETURN => return thread_return(k),
        // (op, changelist, nchanges, 0)
        WQOPS_THREAD_KEVENT_RETURN => return kevent_return(k, arg2, arg3),
        // (op, changelist, nchanges, 0)
        WQOPS_THREAD_WORKLOOP_RETURN => return workloop_return(k, arg2, arg3),
        _ => Err(libc::EINVAL),
    };
    Some(result)
}

fn setup_dispatch(k: &mut Kernel, config: u64, size: i32) -> SysResult {
    let size = usize::try_from(size).map_err(|_| libc::EINVAL)?;
    if !(4..=WORKQ_DISPATCH_CONFIG_SIZE).contains(&size) {
        return Err(libc::EINVAL);
    }
    let bytes = copy_in(k, config, size)?;
    let word = |o: usize| {
        bytes
            .get(o..o + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    let version = word(0).ok_or(libc::EINVAL)?;
    let flags = word(4).unwrap_or(0);
    if !(WORKQ_DISPATCH_MIN_SUPPORTED_VERSION..=WORKQ_DISPATCH_CONFIG_VERSION).contains(&version)
        || flags & !WORKQ_DISPATCH_SUPPORTED_FLAGS != 0
    {
        return Err(libc::ENOTSUP);
    }
    // The queue serial number and label offsets only feed xnu's thread
    // introspection, which this kernel does not offer.
    Ok((0, 0))
}

fn request_threads(k: &mut Kernel, count: u64, priority: i32) -> SysResult {
    let request = Request::from_priority(priority as u32 as u64);
    let spawn = {
        let mut state = k.process.workq.lock();
        if !state.open {
            return Err(libc::EINVAL);
        }
        state
            .pending
            .extend(std::iter::repeat_n(request, count as usize));
        k.process.workq.grant(&mut state)
    };
    spawn_all(&k.process, spawn);
    Ok((0, 0))
}

fn should_narrow(k: &mut Kernel) -> SysResult {
    let Some(item) = k.workq.and_then(|t| t.item) else {
        return Err(libc::EINVAL);
    };
    if !item.constrained() {
        return Err(libc::EINVAL);
    }
    let state = k.process.workq.lock();
    let narrow = state.constrained_running > k.process.workq.constrained_limit;
    Ok((u64::from(narrow), 0))
}

/// Finish the thread's item, then park until a request needs it.
fn thread_return(k: &mut Kernel) -> Option<SysResult> {
    let Some(item) = k.workq.as_mut().and_then(|t| t.item.take()) else {
        return Some(Err(libc::EINVAL));
    };
    finish_item(k, item);
    park_and_run(k);
    None
}

/// A kevent thread is done with its events: apply its changes, then hand it
/// any its bucket gained meanwhile, or let it go.
fn kevent_return(k: &mut Kernel, changelist: u64, count: i32) -> Option<SysResult> {
    let Some(item) = k.workq.and_then(|t| t.item) else {
        return Some(Err(libc::EINVAL));
    };
    if !matches!(item.service, Service::Kevent(_)) {
        return Some(Err(libc::EINVAL));
    }
    let count = usize::try_from(count).unwrap_or(0);
    if let Err(errno) = crate::kevent::apply_workq_changes(k, changelist, count) {
        eprintln!("[hv] kevent thread's changes failed: errno {errno}");
    }
    if !start_item(k, item) {
        k.workq.as_mut().unwrap().item = None;
        park_and_run(k);
    }
    None
}

/// A workloop thread is done with its events: apply its changes, then hand
/// it their errors or the workloop's next events, or let it go.
fn workloop_return(k: &mut Kernel, changelist: u64, count: i32) -> Option<SysResult> {
    let Some(item) = k.workq.and_then(|t| t.item) else {
        return Some(Err(libc::EINVAL));
    };
    let Service::Workloop(id) = item.service else {
        return Some(Err(libc::EINVAL));
    };
    let thread = k.workq.expect("a workqueue thread").kport;
    crate::workloop::apply_return(
        k,
        id,
        changelist,
        usize::try_from(count).unwrap_or(0),
        thread,
    );
    if !start_item(k, item) {
        k.workq.as_mut().unwrap().item = None;
        park_and_run(k);
    }
    None
}

fn finish_item(k: &Kernel, item: Request) {
    match item.service {
        // Leaving without its events delivered would strand them.
        Service::Kevent(bucket) => crate::kevent::release_bucket(&k.process, bucket),
        Service::Workloop(id) => {
            crate::workloop::release(&k.process, id, k.workq.expect("a workqueue thread").kport)
        }
        Service::Item if item.constrained() => k.process.workq.lock().constrained_running -= 1,
        Service::Item => {}
    }
}

/// Park until a request needs this thread, then set it up to run it, or
/// to end itself if none comes for [`WQ_REDUCE_POOL_WINDOW`].
fn park_and_run(k: &mut Kernel) {
    let process = k.process.clone();
    let workq = &process.workq;
    let control = k.control.clone();
    let kport = k.workq.expect("a workqueue thread").kport;
    let wake = WAKE.with(Arc::clone);
    loop {
        let (next, spawn) = k.wait(|_| {
            let mut state = workq.lock();
            state.parked.push(Parked {
                kport,
                wake: wake.clone(),
                granted: None,
            });
            let spawn = workq.grant(&mut state);
            let deadline = Instant::now() + WQ_REDUCE_POOL_WINDOW;
            loop {
                // Gone if exec forgot the threads it is ending.
                let Some(at) = state.parked.iter().rposition(|t| t.kport == kport) else {
                    return (None, spawn);
                };
                let left = deadline.saturating_duration_since(Instant::now());
                if state.parked[at].granted.is_some() || control.is_ending() || left.is_zero() {
                    return (state.parked.remove(at).granted, spawn);
                }
                state = wake.wait_timeout(state, left).unwrap().0;
            }
        });
        spawn_all(&process, spawn);
        if control.is_ending() {
            // The run loop ends the thread before it reaches guest code.
            return;
        }
        let Some(next) = next else {
            start_exit(k);
            return;
        };
        if start_item(k, next) {
            return;
        }
    }
}

/// Run `f`, which may block, without counting a constrained item against
/// the limit, so queued work can get a thread meanwhile. xnu does this from
/// the scheduler whenever a workqueue thread blocks.
///
/// FIXME (ACCURACY): only calls routed through here count as blocking.
pub(crate) fn blocking<R>(k: &mut Kernel, f: impl FnOnce(&mut Kernel) -> R) -> R {
    let constrained = k
        .workq
        .and_then(|t| t.item)
        .is_some_and(|i| i.constrained());
    if !constrained {
        return k.wait(f);
    }
    let process = k.process.clone();
    let spawn = {
        let mut state = process.workq.lock();
        state.constrained_running -= 1;
        process.workq.grant(&mut state)
    };
    spawn_all(&process, spawn);
    let result = k.wait(f);
    process.workq.lock().constrained_running += 1;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn park(state: &mut State, kport: u32) {
        state.parked.push(Parked {
            kport,
            wake: Arc::new(Condvar::new()),
            granted: None,
        });
    }

    #[test]
    fn requests_go_to_the_threads_parked_last_and_then_to_new_ones() {
        let workq = Workqueue::default();
        let mut state = workq.lock();
        (1..=3).for_each(|kport| park(&mut state, kport));
        let request = |id| Request {
            qos: THREAD_QOS_LEGACY,
            overcommit: true,
            service: Service::Workloop(id),
        };
        let granted = |state: &State| -> Vec<_> {
            let services = state.parked.iter().map(|t| t.granted.map(|r| r.service));
            services.collect()
        };

        state.pending.push_back(request(1));
        assert!(workq.grant(&mut state).is_empty());
        assert_eq!(
            granted(&state),
            [None, None, Some(Service::Workloop(1))],
            "one request wakes one thread"
        );

        state.pending.extend((2..=4).map(request));
        assert_eq!(
            workq
                .grant(&mut state)
                .iter()
                .map(|r| r.service)
                .collect::<Vec<_>>(),
            [Service::Workloop(4)]
        );
        assert_eq!(
            granted(&state),
            [3, 2, 1].map(|id| Some(Service::Workloop(id)))
        );
    }
}
