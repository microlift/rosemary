//! Workloops (`kevent_id`, `EVFILT_WORKLOOP`), after xnu's `kqworkloop` and
//! its `filt_wl*` filter: what libdispatch's serial queues and
//! `dispatch_sync` run on.
//!
//! A workloop is named by the address of the queue it stands for. Its thread
//! request knote asks for a workqueue thread to drain the queue. Sync waiter
//! knotes, named by the waiting thread's port, park `dispatch_sync` callers
//! until the drainer hands them the queue. Before a change is applied, the
//! queue's state word in guest memory is compared with what the caller saw,
//! and it names the thread that owns the queue once a waiter has been handed
//! it. A workloop is serviced by at most one thread, and by none while it
//! has an owner.
//!
//! Knotes of other filters (the sources of a queue's hierarchy) live on one
//! host kqueue shared by every workloop. Each is registered there
//! `EV_UDATA_SPECIFIC` with a token of its own as udata, so equal idents on
//! different workloops stay apart, and a watcher thread routes fired events
//! back to their workloop.

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use crate::kernel::{Kernel, Process};
use crate::kevent::{
    EV_ADD, EV_CLEAR, EV_DELETE, EV_DISABLE, EV_DISPATCH2, EV_ENABLE, EV_ERROR, EV_ONESHOT,
    EV_UDATA_SPECIFIC, EVFILT_MACHPORT, EVFILT_WORKLOOP, Event, KEV_DATA, KEV_EXT, KEV_FFLAGS,
    KEV_FILTER, KEV_FLAGS, KEV_IDENT, KEV_QOS, KEV_UDATA, KEVENT_FLAG_ERROR_EVENTS,
    KEVENT_FLAG_IMMEDIATE, KEVENT_QOS_SIZE, MACH_RCV_MSG, MAX_EVENTS, WQ_KEVENT_DATA_SIZE,
    WQ_KEVENT_LIST_LEN, host_kevent, put, u16_at, u32_at, u64_at,
};
use crate::syscall::{Args, SysResult, copy_in, copy_out};

/// `kevent_id`'s flag naming a workloop.
const KEVENT_FLAG_WORKLOOP: u32 = 0x400;
/// The workloop must already exist, or must not.
const KEVENT_FLAG_DYNAMIC_KQ_MUST_EXIST: u32 = 0x20000;
const KEVENT_FLAG_DYNAMIC_KQ_MUST_NOT_EXIST: u32 = 0x40000;
const KEVENT_ID_FLAGS: u32 = KEVENT_FLAG_IMMEDIATE
    | KEVENT_FLAG_ERROR_EVENTS
    | KEVENT_FLAG_WORKLOOP
    | KEVENT_FLAG_DYNAMIC_KQ_MUST_EXIST
    | KEVENT_FLAG_DYNAMIC_KQ_MUST_NOT_EXIST;

/// `EVFILT_WORKLOOP` commands, one per knote.
const NOTE_WL_THREAD_REQUEST: u32 = 0x1;
const NOTE_WL_SYNC_WAIT: u32 = 0x4;
const NOTE_WL_SYNC_WAKE: u32 = 0x8;
const NOTE_WL_COMMANDS_MASK: u32 = 0x8000_000f;
/// Updates a change may carry.
const NOTE_WL_UPDATE_QOS: u32 = 0x10;
const NOTE_WL_END_OWNERSHIP: u32 = 0x20;
const NOTE_WL_DISCOVER_OWNER: u32 = 0x80;
const NOTE_WL_IGNORE_ESTALE: u32 = 0x100;
const NOTE_WL_UPDATES_MASK: u32 = 0x1f0;

/// `ext[]` slots: the state word's address, which bits to compare, and the
/// value the caller expects (replaced by the value found).
const EXT_WL_ADDR: usize = KEV_EXT + 8;
const EXT_WL_MASK: usize = KEV_EXT + 16;
const EXT_WL_VALUE: usize = KEV_EXT + 24;

/// A dispatch lock keeps its owner's port name with the low bits borrowed
/// for flags; xnu's `ipc_entry_name_mask` restores them.
const PORT_NAME_LOW_BITS: u32 = 0x3;

const PTHREAD_PRIORITY_QOS_CLASS_MASK: u64 = 0x003f_ff00;

/// The list a servicing thread is handed sits just below its `pthread_t`,
/// with the workloop's id in the 8 bytes below the list.
pub const WORKLOOP_ID_SIZE: u64 = 8;

/// A workloop knote is named by its ident, plus udata when that is part of
/// its identity. Its filter is always `EVFILT_WORKLOOP`.
type Key = (u64, u64);

fn key_of(c: &[u8]) -> Key {
    let udata = if u16_at(c, KEV_FLAGS) & EV_UDATA_SPECIFIC != 0 {
        u64_at(c, KEV_UDATA)
    } else {
        0
    };
    (u64_at(c, KEV_IDENT), udata)
}

/// A knote of another filter: ident, filter, and udata when part of its identity.
type HostKey = (u64, i16, u64);

/// Where a host knote's events go.
#[derive(Clone, Copy)]
struct Route {
    workloop: u64,
    key: HostKey,
    /// The guest's udata, and whether it registered `EV_UDATA_SPECIFIC`.
    udata: u64,
    specific: bool,
    /// `EVFILT_MACHPORT` receive options, when it receives on delivery.
    receive: Option<u32>,
}

/// The host kqueue holding every workloop's other knotes, by token.
struct HostKqueue {
    fd: OwnedFd,
    routes: Mutex<HashMap<u64, Route>>,
    next_token: AtomicU64,
}

#[derive(Clone)]
struct Knote {
    flags: u16,
    /// The command and the last updates applied.
    sfflags: u32,
    qos: u32,
    udata: u64,
    ext: [u64; 4],
    /// A thread request that fired and has not been delivered, which waits
    /// while it is disabled.
    active: bool,
}

impl Knote {
    fn command(&self) -> u32 {
        self.sfflags & NOTE_WL_COMMANDS_MASK
    }

    fn deliverable(&self) -> bool {
        self.active && self.flags & EV_DISABLE == 0
    }

    /// `knote_apply_touch`: enable or disable it as a change asks.
    fn apply_enable(&mut self, flags: u16) {
        if flags & EV_DISABLE != 0 {
            self.flags = (self.flags & !EV_ENABLE) | EV_DISABLE;
        } else if flags & EV_ENABLE != 0 {
            self.flags = (self.flags & !EV_DISABLE) | EV_ENABLE;
        }
    }

    /// Whether a sync waiter on it must keep waiting.
    fn holds_waiter(&self) -> bool {
        self.sfflags & (NOTE_WL_SYNC_WAIT | NOTE_WL_SYNC_WAKE) == NOTE_WL_SYNC_WAIT
    }

    fn event(&self, ident: u64) -> Event {
        let mut e = [0; KEVENT_QOS_SIZE];
        put(&mut e, KEV_IDENT, &ident.to_le_bytes());
        put(&mut e, KEV_FILTER, &EVFILT_WORKLOOP.to_le_bytes());
        put(&mut e, KEV_FLAGS, &self.flags.to_le_bytes());
        put(&mut e, KEV_QOS, &self.qos.to_le_bytes());
        put(&mut e, KEV_UDATA, &self.udata.to_le_bytes());
        put(&mut e, KEV_FFLAGS, &self.sfflags.to_le_bytes());
        for (i, x) in self.ext.iter().enumerate() {
            put(&mut e, KEV_EXT + 8 * i, &x.to_le_bytes());
        }
        e
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Servicer {
    #[default]
    None,
    /// A workqueue thread was asked for.
    Requested,
    /// Bound to the thread with this port.
    Bound(u32),
}

/// A knote registered on the shared host kqueue.
#[derive(Clone, Copy)]
struct HostKnote {
    token: u64,
    /// The host drops it as it fires, maybe before the watcher has seen it.
    oneshot: bool,
    /// A oneshot that fired, kept until its event is delivered.
    fired: bool,
}

#[derive(Default)]
struct State {
    knotes: HashMap<Key, Knote>,
    /// The thread draining the queue outside a servicing thread, by port.
    owner: Option<u32>,
    /// `kevent_id` calls using the workloop, which keep it alive.
    callers: usize,
    servicer: Servicer,
    /// Errors from the bound thread's last return: its next delivery.
    errors: Vec<Event>,
    host_knotes: HashMap<HostKey, HostKnote>,
    /// Their fired events, with the token each fired for and the receive
    /// options of a Mach port knote that receives on delivery.
    events: VecDeque<(u64, Event, Option<u32>)>,
    /// Made by `KQ_WORKLOOP_CREATE`, so kept until `KQ_WORKLOOP_DESTROY`.
    created: bool,
    /// Removed from the table; a caller holding it must look again.
    dead: bool,
}

impl State {
    /// Whether nothing refers to the workloop. An owner does not count: xnu
    /// frees an owned workloop, and forgets the owner with it.
    fn idle(&self) -> bool {
        !self.created
            && self.callers == 0
            && self.knotes.is_empty()
            && self.host_knotes.is_empty()
            && self.events.is_empty()
            && self.servicer == Servicer::None
            && self.errors.is_empty()
    }

    /// The priority to request a servicing thread at, if one is needed now.
    fn needs_thread(&self) -> Option<u64> {
        if self.servicer != Servicer::None || self.owner.is_some() {
            return None;
        }
        self.knotes
            .values()
            .find(|kn| kn.deliverable())
            .map(|kn| u64::from(kn.qos))
            .or_else(|| {
                self.events
                    .front()
                    .map(|(_, e, _)| u64::from(u32_at(e, KEV_QOS)))
            })
    }

    /// Forget the undelivered events of the host knote registered as `token`.
    fn drop_events(&mut self, token: u64) {
        self.events.retain(|&(t, _, _)| t != token);
    }

    /// Take up to `room` host knote events, dropping the oneshots they end.
    fn take_events(&mut self, room: usize) -> Vec<(Event, Option<u32>)> {
        let take = self.events.len().min(room);
        let mut taken = Vec::with_capacity(take);
        for (token, e, receive) in self.events.drain(..take) {
            self.host_knotes
                .retain(|_, kn| !(kn.fired && kn.token == token));
            taken.push((e, receive));
        }
        taken
    }
}

pub struct Workloop {
    id: u64,
    state: Mutex<State>,
    /// Signalled when a sync waiter may have been woken.
    woken: Condvar,
}

/// The process's workloops, by id.
#[derive(Default)]
pub struct Workloops {
    table: Mutex<HashMap<u64, Arc<Workloop>>>,
    host: Mutex<Option<Arc<HostKqueue>>>,
}

impl Workloop {
    fn new(id: u64) -> Arc<Self> {
        Arc::new(Workloop {
            id,
            state: Mutex::default(),
            woken: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Workloops {
    /// Forget every workloop, once no thread uses one, as exec does.
    pub fn reset(&self) {
        self.table.lock().unwrap().clear();
    }

    fn get(&self, id: u64) -> Option<Arc<Workloop>> {
        self.table.lock().unwrap().get(&id).cloned()
    }

    /// Look up or create workloop `id` for a `kevent_id` call, as its flags
    /// allow, and keep it alive until [`end_call`].
    fn begin_call(&self, id: u64, flags: u32) -> Result<Arc<Workloop>, i32> {
        loop {
            let wl = {
                let mut table = self.table.lock().unwrap();
                match table.get(&id) {
                    Some(_) if flags & KEVENT_FLAG_DYNAMIC_KQ_MUST_NOT_EXIST != 0 => {
                        return Err(libc::EEXIST);
                    }
                    Some(wl) => wl.clone(),
                    None if flags & KEVENT_FLAG_DYNAMIC_KQ_MUST_EXIST != 0 => {
                        return Err(libc::ENOENT);
                    }
                    None => table.entry(id).or_insert(Workloop::new(id)).clone(),
                }
            };
            let mut state = wl.lock();
            if !state.dead {
                state.callers += 1;
                drop(state);
                return Ok(wl);
            }
        }
    }

    /// Run `f` on the live workloop `id`, created if needed, locked.
    fn with_live<R>(
        &self,
        id: u64,
        f: impl FnOnce(&Arc<Workloop>, MutexGuard<'_, State>) -> R,
    ) -> R {
        loop {
            let wl = self
                .table
                .lock()
                .unwrap()
                .entry(id)
                .or_insert_with(|| Workloop::new(id))
                .clone();
            let state = wl.lock();
            if !state.dead {
                return f(&wl, state);
            }
        }
    }

    /// Forget `wl` once nothing refers to it, as xnu frees an unused
    /// workloop: its id is a queue address and may be reused.
    fn release_if_idle(&self, wl: &Arc<Workloop>, state: &mut State) {
        if !state.idle() {
            return;
        }
        let mut table = self.table.lock().unwrap();
        if table.get(&wl.id).is_some_and(|w| Arc::ptr_eq(w, wl)) {
            table.remove(&wl.id);
        }
        state.dead = true;
    }
}

/// Ask for a servicing thread if `state` needs one now. Unlocks `state`.
fn kick(process: &Arc<Process>, wl: &Arc<Workloop>, mut state: MutexGuard<'_, State>) {
    let Some(pp) = state.needs_thread() else {
        process.workloops.release_if_idle(wl, &mut state);
        return;
    };
    state.servicer = Servicer::Requested;
    drop(state);
    crate::workq::request_workloop_thread(process, wl.id, pp);
}

/// Let go of a workloop [`Workloops::begin_call`] returned.
fn end_call(process: &Arc<Process>, wl: &Arc<Workloop>) {
    let mut state = wl.lock();
    state.callers -= 1;
    kick(process, wl, state);
}

/// The shared host kqueue, created and watched on first use.
fn host_kqueue(process: &Arc<Process>) -> Result<Arc<HostKqueue>, i32> {
    let mut slot = process.workloops.host.lock().unwrap();
    if let Some(kq) = slot.as_ref() {
        return Ok(kq.clone());
    }
    // SAFETY: kqueue() returns a new descriptor or -1.
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        return Err(libc::ENOMEM);
    }
    let kq = Arc::new(HostKqueue {
        // SAFETY: a fresh descriptor this process owns.
        fd: unsafe { OwnedFd::from_raw_fd(fd) },
        routes: Mutex::default(),
        next_token: AtomicU64::new(1),
    });
    // Before anyone can ask the watcher to stop.
    crate::kevent::add_stop(fd)?;
    let (process, watched) = (process.clone(), kq.clone());
    std::thread::Builder::new()
        .name("guest workloop kqueue watcher".into())
        .spawn(move || watch(process, watched))
        .map_err(|_| libc::EAGAIN)?;
    *slot = Some(kq.clone());
    Ok(kq)
}

/// Make one change on a host kqueue, returning the error it reports for it.
fn change_host_knote(kq: &HostKqueue, change: &Event) -> Result<(), i32> {
    let mut error = [0; KEVENT_QOS_SIZE];
    let n = host_kevent(
        kq.fd.as_raw_fd(),
        change,
        &mut error,
        KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS,
    )?;
    match u64_at(&error, KEV_DATA) {
        errno if n == 1 && errno != 0 => Err(errno as i32),
        _ => Ok(()),
    }
}

/// Register, change or delete a knote of another filter on workloop `id`.
fn apply_host(process: &Arc<Process>, id: u64, state: &mut State, c: &Event) -> Result<(), i32> {
    let mut change = *c;
    let _files = process
        .fds
        .lock()
        .unwrap()
        .knotes_to_host(&mut change, KEVENT_QOS_SIZE)?;
    apply_host_knote(&*host_kqueue(process)?, id, state, c, change)
}

/// Apply change `c`, which names descriptors as the host does in `change`.
fn apply_host_knote(
    kq: &HostKqueue,
    id: u64,
    state: &mut State,
    c: &Event,
    mut change: Event,
) -> Result<(), i32> {
    let (flags, filter) = (u16_at(c, KEV_FLAGS), u16_at(c, KEV_FILTER) as i16);
    if filter == EVFILT_MACHPORT && u64_at(c, KEV_EXT) != 0 {
        eprintln!("[hv] unimplemented EVFILT_MACHPORT receive into a caller's buffer");
        return Err(libc::ENOTSUP);
    }
    // The host only reports that the port has a message; it is received at delivery.
    let receive = (filter == EVFILT_MACHPORT && u32_at(c, KEV_FFLAGS) & MACH_RCV_MSG != 0)
        .then(|| u32_at(c, KEV_FFLAGS));
    let specific = flags & EV_UDATA_SPECIFIC != 0;
    let udata = u64_at(c, KEV_UDATA);
    let key = (
        u64_at(c, KEV_IDENT),
        filter,
        if specific { udata } else { 0 },
    );
    let deletes = flags & EV_DELETE != 0;
    let known = state.host_knotes.get(&key).copied();
    if known.is_none() && deletes && flags & EV_ADD != 0 {
        return Ok(());
    }
    if known.is_none_or(|kn| kn.fired && !deletes) && flags & EV_ADD == 0 {
        return Err(libc::ENOENT);
    }
    let adds = !deletes && flags & EV_ADD != 0;
    let token = match known {
        // Adding a oneshot again makes a new knote, which an earlier firing
        // still on its way cannot end.
        Some(kn) if !(adds && kn.oneshot) => kn.token,
        _ => kq.next_token.fetch_add(1, Ordering::Relaxed),
    };
    put(
        &mut change,
        KEV_FLAGS,
        &(flags | EV_UDATA_SPECIFIC).to_le_bytes(),
    );
    put(&mut change, KEV_UDATA, &token.to_le_bytes());
    if receive.is_some() {
        put(&mut change, KEV_FFLAGS, &0u32.to_le_bytes());
    }
    // Held from before the knote can fire until its route is known: the
    // watcher drops an event without one.
    let mut routes = kq.routes.lock().unwrap();
    let forget = |state: &mut State, routes: &mut HashMap<u64, Route>, token| {
        state.host_knotes.remove(&key);
        routes.remove(&token);
        // A deleted knote's events are never delivered.
        state.drop_events(token);
    };
    if deletes {
        let deleted = match change_host_knote(kq, &change) {
            Err(libc::ENOENT) if known.is_some_and(|kn| kn.oneshot) => Ok(()),
            deleted => deleted,
        };
        // The host also drops a knote whose descriptor was closed.
        if matches!(deleted, Ok(()) | Err(libc::ENOENT)) {
            forget(state, &mut routes, token);
        }
        return deleted;
    }
    change_host_knote(kq, &change)?;
    if let Some(old) = known.filter(|kn| kn.token != token) {
        let mut delete = change;
        put(
            &mut delete,
            KEV_FLAGS,
            &(EV_DELETE | EV_UDATA_SPECIFIC).to_le_bytes(),
        );
        put(&mut delete, KEV_UDATA, &old.token.to_le_bytes());
        match change_host_knote(kq, &delete) {
            Ok(()) | Err(libc::ENOENT) => {}
            Err(e) => return Err(e),
        }
        forget(state, &mut routes, old.token);
    }
    if adds {
        // Touching a knote does not change whether it is a oneshot.
        state.host_knotes.entry(key).or_insert(HostKnote {
            token,
            oneshot: is_oneshot(flags),
            fired: false,
        });
        let route = Route {
            workloop: id,
            key,
            udata,
            specific,
            receive,
        };
        routes.insert(token, route);
    }
    Ok(())
}

/// Whether a knote with these flags is dropped when it fires.
fn is_oneshot(flags: u16) -> bool {
    flags & EV_ONESHOT != 0 && flags & EV_DISPATCH2 != EV_DISPATCH2
}

/// Route host knote events to their workloops as they fire.
fn watch(process: Arc<Process>, kq: Arc<HostKqueue>) {
    let mut events = vec![0u8; WQ_KEVENT_LIST_LEN * KEVENT_QOS_SIZE];
    loop {
        let n = match host_kevent(kq.fd.as_raw_fd(), &[], &mut events, 0) {
            Ok(n) => n,
            Err(libc::EINTR) => continue,
            Err(e) => {
                eprintln!("rosemary-hv: workloop kqueue failed: errno {e}");
                std::process::exit(134);
            }
        };
        for e in events[..n * KEVENT_QOS_SIZE].chunks(KEVENT_QOS_SIZE) {
            let mut e: Event = e.try_into().unwrap();
            let token = u64_at(&e, KEV_UDATA);
            let Some(route) = kq.routes.lock().unwrap().get(&token).copied() else {
                continue;
            };
            let Some(wl) = process.workloops.get(route.workloop) else {
                continue;
            };
            let mut state = wl.lock();
            // Deleted, or deleted and added again, since it fired.
            let Some(kn) = state
                .host_knotes
                .get_mut(&route.key)
                .filter(|kn| kn.token == token)
            else {
                continue;
            };
            let flags = u16_at(&e, KEV_FLAGS);
            if kn.oneshot {
                kn.fired = true;
                kq.routes.lock().unwrap().remove(&token);
            }
            let flags = if route.specific {
                flags
            } else {
                flags & !EV_UDATA_SPECIFIC
            };
            put(&mut e, KEV_FLAGS, &flags.to_le_bytes());
            put(&mut e, KEV_UDATA, &route.udata.to_le_bytes());
            state.events.push_back((token, e, route.receive));
            kick(&process, &wl, state);
        }
    }
}

/// Read the 64-bit state word at `va` as one access, as `copyin_atomic64` does.
fn read_state_word(k: &Kernel, va: u64) -> Result<u64, i32> {
    if !va.is_multiple_of(size_of::<u64>() as u64) {
        return Err(libc::EINVAL);
    }
    let host = crate::sync::host_address(k, va).map_err(|_| libc::EFAULT)?;
    // SAFETY: an aligned word of mapped guest memory, which other vCPUs may
    // write concurrently, hence the atomic load.
    Ok(unsafe { &*(host as *const AtomicU64) }.load(Ordering::Acquire))
}

/// Reads the state word at a guest address.
type ReadWord<'a> = &'a dyn Fn(u64) -> Result<u64, i32>;

/// `filt_wlupdate`: compare the state word with what the change expects and
/// apply its ownership update, made by the thread with port `caller`.
/// Writes the value found into the change. Ownership ends even if the state
/// word does not match, as the thread no longer drains the queue either way.
fn update(read: ReadWord, state: &mut State, c: &mut Event, caller: u32) -> Result<(), i32> {
    let fflags = u32_at(c, KEV_FFLAGS);
    let addr = u64_at(c, EXT_WL_ADDR);
    let mut new_owner = state.owner;
    let mut result = Ok(());
    if addr != 0 {
        let value = read(addr)?;
        let (mask, expected) = (u64_at(c, EXT_WL_MASK), u64_at(c, EXT_WL_VALUE));
        put(c, EXT_WL_VALUE, &value.to_le_bytes());
        if value & mask != expected & mask {
            result = Err(libc::ESTALE);
        } else if fflags & NOTE_WL_DISCOVER_OWNER != 0 {
            let name = value as u32 & !PORT_NAME_LOW_BITS;
            if name != 0 {
                // FIXME (ACCURACY): xnu fails with EOWNERDEAD when the name
                // is not a thread of the task.
                new_owner = Some(name | PORT_NAME_LOW_BITS);
            }
        }
    }
    // Only the owner can end its ownership: a waiter it handed the queue to
    // may already own it.
    if fflags & NOTE_WL_END_OWNERSHIP != 0 && new_owner == Some(caller) {
        new_owner = None;
    }
    // A servicing thread is never also tracked as the owner.
    if let Servicer::Bound(thread) = state.servicer
        && new_owner == Some(thread)
    {
        new_owner = None;
    }
    state.owner = new_owner;
    result
}

/// `filt_wlvalidate_kev_flags`: what a change may do to an existing knote.
fn validate_existing(kn: &Knote, c: &[u8]) -> Result<(), i32> {
    let (flags, fflags) = (u16_at(c, KEV_FLAGS), u32_at(c, KEV_FFLAGS));
    if fflags & NOTE_WL_DISCOVER_OWNER != 0 && flags & EV_DELETE != 0 {
        return Err(libc::EINVAL);
    }
    if fflags & NOTE_WL_UPDATE_QOS != 0
        && (flags & EV_DELETE != 0 || kn.command() != NOTE_WL_THREAD_REQUEST)
    {
        return Err(libc::EINVAL);
    }
    if fflags & NOTE_WL_UPDATE_QOS != 0 && !has_qos(c) {
        return Err(libc::ERANGE);
    }
    match fflags & NOTE_WL_COMMANDS_MASK {
        // Thread requests only update themselves.
        NOTE_WL_THREAD_REQUEST if kn.command() == NOTE_WL_THREAD_REQUEST => Ok(()),
        NOTE_WL_SYNC_WAIT if fflags & NOTE_WL_END_OWNERSHIP != 0 => Err(libc::EINVAL),
        NOTE_WL_SYNC_WAIT | NOTE_WL_SYNC_WAKE => {
            let sync = kn.command() & (NOTE_WL_SYNC_WAIT | NOTE_WL_SYNC_WAKE) != 0;
            // Sync knotes are never enabled: they are not delivered.
            if !sync || flags & (EV_ENABLE | EV_DELETE) == EV_ENABLE {
                Err(libc::EINVAL)
            } else {
                Ok(())
            }
        }
        _ => Err(libc::EINVAL),
    }
}

fn has_qos(c: &[u8]) -> bool {
    u64::from(u32_at(c, KEV_QOS)) & PTHREAD_PRIORITY_QOS_CLASS_MASK != 0
}

/// `filt_wlattach`'s checks on a new knote.
fn validate_new(id: u64, state: &State, c: &[u8]) -> Result<(), i32> {
    let (ident, flags, fflags) = (
        u64_at(c, KEV_IDENT),
        u16_at(c, KEV_FLAGS),
        u32_at(c, KEV_FFLAGS),
    );
    match fflags & NOTE_WL_COMMANDS_MASK {
        NOTE_WL_THREAD_REQUEST if ident != id => Err(libc::EINVAL),
        NOTE_WL_THREAD_REQUEST if !has_qos(c) => Err(libc::ERANGE),
        // A workloop has one thread request.
        NOTE_WL_THREAD_REQUEST
            if state
                .knotes
                .values()
                .any(|kn| kn.command() == NOTE_WL_THREAD_REQUEST) =>
        {
            Err(libc::EALREADY)
        }
        NOTE_WL_THREAD_REQUEST => Ok(()),
        // Sync knotes are named by a thread, never by the workloop.
        NOTE_WL_SYNC_WAIT | NOTE_WL_SYNC_WAKE
            if ident == id || flags & EV_DISABLE == 0 || fflags & NOTE_WL_END_OWNERSHIP != 0 =>
        {
            Err(libc::EINVAL)
        }
        NOTE_WL_SYNC_WAIT | NOTE_WL_SYNC_WAKE => Ok(()),
        command => {
            // NOTE_WL_SYNC_IPC: workloops bound to Mach ports.
            eprintln!("[hv] unimplemented EVFILT_WORKLOOP command {command:#x}");
            Err(libc::ENOTSUP)
        }
    }
}

/// What applying a change asks of the caller.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Done,
    /// Park until the sync knote `Key` is woken or dropped.
    Wait(Key),
}

/// Apply one change to workloop `id` (`kevent_register`).
fn apply(
    k: &Kernel,
    id: u64,
    state: &mut State,
    c: &mut Event,
    caller: u32,
) -> Result<Outcome, i32> {
    if u16_at(c, KEV_FILTER) as i16 == EVFILT_WORKLOOP {
        apply_workloop(&|va| read_state_word(k, va), id, state, c, caller)
    } else {
        apply_host(&k.process, id, state, c).map(|()| Outcome::Done)
    }
}

/// Apply one `EVFILT_WORKLOOP` change, with the filter's attach, touch and drop.
fn apply_workloop(
    read: ReadWord,
    id: u64,
    state: &mut State,
    c: &mut Event,
    caller: u32,
) -> Result<Outcome, i32> {
    let key = key_of(c);
    let requested = u16_at(c, KEV_FLAGS);
    let fflags = u32_at(c, KEV_FFLAGS);
    // Deleting and disabling overrule adding and enabling.
    let mut flags = requested;
    if flags & EV_DELETE != 0 {
        flags &= !EV_ADD;
    }
    if flags & EV_DISABLE != 0 {
        flags &= !EV_ENABLE;
    }
    put(c, KEV_FLAGS, &flags.to_le_bytes());
    let hides_stale = fflags & NOTE_WL_IGNORE_ESTALE != 0;
    let command = fflags & NOTE_WL_COMMANDS_MASK;

    let Some(kn) = state.knotes.get(&key) else {
        if flags & EV_ADD == 0 {
            // Adding and deleting at once only means "make sure it is gone".
            let soft_delete = EV_ADD | EV_DELETE;
            return if requested & soft_delete == soft_delete {
                Ok(Outcome::Done)
            } else {
                Err(libc::ENOENT)
            };
        }
        validate_new(id, state, c)?;
        match update(read, state, c, caller) {
            Ok(()) => {}
            // Hiding the error does not add the knote: a wake kept from a
            // stale change would let its thread's next wait return at once.
            Err(libc::ESTALE) if hides_stale => return Ok(Outcome::Done),
            Err(e) => return Err(e),
        }
        let mut kn = Knote {
            flags: flags & !EV_ADD,
            sfflags: fflags,
            qos: u32_at(c, KEV_QOS),
            udata: u64_at(c, KEV_UDATA),
            ext: ext_of(c),
            active: false,
        };
        if command == NOTE_WL_THREAD_REQUEST {
            // Delivering consumes the request; only a touch renews it.
            kn.flags |= EV_CLEAR;
            kn.active = true;
        }
        state.knotes.insert(key, kn);
        return Ok(if command == NOTE_WL_SYNC_WAIT {
            Outcome::Wait(key)
        } else {
            Outcome::Done
        });
    };

    validate_existing(kn, c)?;
    let updated = update(read, state, c, caller);
    let kn = state.knotes.get_mut(&key).unwrap();
    kn.ext = ext_of(c);
    let stale = match updated {
        Ok(()) => false,
        Err(libc::ESTALE) if hides_stale => true,
        Err(e) => return Err(e),
    };
    if flags & EV_DELETE != 0 {
        if !stale {
            // Dropping a waiter's knote wakes it.
            state.knotes.remove(&key);
        }
        return Ok(Outcome::Done);
    }
    kn.apply_enable(flags);
    if stale {
        return Ok(Outcome::Done);
    }
    kn.sfflags = (kn.sfflags & !NOTE_WL_UPDATES_MASK) | fflags;
    if fflags & NOTE_WL_UPDATE_QOS != 0 {
        kn.qos = u32_at(c, KEV_QOS);
    }
    if command == NOTE_WL_THREAD_REQUEST {
        kn.active = true;
    }
    Ok(if command == NOTE_WL_SYNC_WAIT && kn.holds_waiter() {
        Outcome::Wait(key)
    } else {
        Outcome::Done
    })
}

fn ext_of(c: &[u8]) -> [u64; 4] {
    core::array::from_fn(|i| u64_at(c, KEV_EXT + 8 * i))
}

fn set_error(c: &mut Event, errno: i32) {
    let flags = u16_at(c, KEV_FLAGS) | EV_ERROR;
    put(c, KEV_FLAGS, &flags.to_le_bytes());
    put(c, KEV_DATA, &i64::from(errno).to_le_bytes());
}

/// `kevent_id(id, changelist, nchanges, eventlist, nevents, data_out, data_available, flags)`.
pub(crate) fn kevent_id(k: &mut Kernel, a: &Args) -> SysResult {
    let (id, nchanges, nevents, flags) = (a.x[0], a.x[2] as usize, a.x[4] as usize, a.x[7] as u32);
    // A data buffer (x5, x6) is accepted and left alone: only change errors
    // come back from a workloop outside its servicing thread, so no message
    // is ever received into it.
    if flags & KEVENT_FLAG_WORKLOOP == 0 {
        eprintln!("[hv] unimplemented kevent_id flags {flags:#x}");
        return Err(libc::ENOTSUP);
    }
    let waits = nevents != 0 && flags & (KEVENT_FLAG_ERROR_EVENTS | KEVENT_FLAG_IMMEDIATE) == 0;
    if flags & !KEVENT_ID_FLAGS != 0 || waits {
        // Waiting for a workloop's events outside a servicing thread.
        eprintln!("[hv] unimplemented kevent_id flags {flags:#x} with {nevents} events");
        return Err(libc::ENOTSUP);
    }
    if nchanges > MAX_EVENTS || nevents > MAX_EVENTS {
        return Err(libc::EINVAL);
    }
    let mut changes = copy_in(k, a.x[1], nchanges * KEVENT_QOS_SIZE)?;
    let process = k.process.clone();
    let wl = process.workloops.begin_call(id, flags)?;
    let result = register(k, &wl, &mut changes, nevents, flags);
    end_call(&process, &wl);
    let (errors, failed) = result;
    copy_out(k, a.x[3], &errors.concat())?;
    match failed {
        Some(errno) => Err(errno),
        None => Ok((errors.len() as u64, 0)),
    }
}

/// Apply `changes` to `wl` in order. Errors are events while there is room
/// for `nevents` of them; one that does not fit ends the call with its errno.
fn register(
    k: &mut Kernel,
    wl: &Arc<Workloop>,
    changes: &mut [u8],
    nevents: usize,
    flags: u32,
) -> (Vec<Event>, Option<i32>) {
    let process = k.process.clone();
    // SAFETY: names this host thread, which runs the guest thread, without a new reference.
    let caller = unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) };
    let mut errors = Vec::new();
    let mut left = changes.len() / KEVENT_QOS_SIZE;
    for c in changes.chunks_mut(KEVENT_QOS_SIZE) {
        let c: &mut Event = c.try_into().unwrap();
        left -= 1;
        let outcome = {
            let mut state = wl.lock();
            let outcome = apply(k, wl.id, &mut state, c, caller);
            // The same call may have just asked for the thread that will wake it.
            kick(&process, wl, state);
            outcome
        };
        wl.woken.notify_all();
        // xnu only waits for the last change, and with room for its error.
        let can_wait = left == 0 && errors.len() < nevents && flags & KEVENT_FLAG_ERROR_EVENTS != 0;
        let errno = match outcome {
            Ok(Outcome::Done) => continue,
            Ok(Outcome::Wait(key)) if can_wait => {
                wait(k, wl, key);
                continue;
            }
            Ok(Outcome::Wait(_)) => libc::ENOTSUP,
            Err(errno) => errno,
        };
        if errors.len() == nevents {
            return (errors, Some(errno));
        }
        set_error(c, errno);
        errors.push(*c);
    }
    (errors, None)
}

/// Park the calling thread until the sync knote `key` is woken or dropped.
fn wait(k: &mut Kernel, wl: &Arc<Workloop>, key: Key) {
    let control = k.control.clone();
    crate::workq::blocking(k, |_| {
        let _state = wl
            .woken
            .wait_while(wl.lock(), |s| {
                s.knotes.get(&key).is_some_and(Knote::holds_waiter) && !control.is_ending()
            })
            .unwrap();
    });
}

/// Apply the changes a servicing thread returns with
/// `WQOPS_THREAD_WORKLOOP_RETURN`. Errors are kept for its next delivery,
/// which the thread is owed, as xnu's parking path returns them.
pub fn apply_return(k: &mut Kernel, id: u64, changelist: u64, count: usize, thread: u32) {
    if count == 0 {
        return;
    }
    let mut changes = match copy_in(k, changelist, count.min(MAX_EVENTS) * KEVENT_QOS_SIZE) {
        Ok(c) => c,
        Err(errno) => {
            eprintln!("[hv] workloop thread's changes unreadable: errno {errno}");
            return;
        }
    };
    let process = k.process.clone();
    let Some(wl) = process.workloops.get(id) else {
        return;
    };
    let mut state = wl.lock();
    for c in changes.chunks_mut(KEVENT_QOS_SIZE) {
        let c: &mut Event = c.try_into().unwrap();
        match apply(k, id, &mut state, c, thread) {
            Ok(Outcome::Done) => {}
            Ok(Outcome::Wait(_)) => {
                // FIXME (ACCURACY): xnu would park the servicer as a sync waiter.
                eprintln!("[hv] unimplemented sync wait from a workloop's servicing thread");
            }
            Err(errno) => {
                set_error(c, errno);
                state.errors.push(*c);
            }
        }
    }
    state.errors.truncate(WQ_KEVENT_LIST_LEN);
    drop(state);
    wl.woken.notify_all();
}

/// Hand the calling thread, with port `thread`, the workloop's pending
/// errors, or else its fired thread request, at `kevent_list`, and bind it.
/// With nothing to deliver, or an owner, the workloop is unbound and `None`
/// returned.
pub fn deliver(
    k: &mut Kernel,
    id: u64,
    kevent_list: u64,
    thread: u32,
) -> Option<crate::kevent::Delivery> {
    let process = k.process.clone();
    let wl = process.workloops.get(id)?;
    let mut state = wl.lock();
    // A thread never services a workloop it owns: xnu forgets the owner.
    if state.owner == Some(thread) {
        state.owner = None;
    }
    let mut events: Vec<(Event, Option<u32>)> = std::mem::take(&mut state.errors)
        .into_iter()
        .map(|e| (e, None))
        .collect();
    if events.is_empty() && state.owner.is_none() {
        for (&(ident, _), kn) in state.knotes.iter_mut() {
            if kn.deliverable() && events.len() < WQ_KEVENT_LIST_LEN {
                kn.active = false;
                events.push((kn.event(ident), None));
            }
        }
        let room = WQ_KEVENT_LIST_LEN - events.len();
        events.extend(state.take_events(room));
    }
    if events.is_empty() {
        if matches!(state.servicer, Servicer::Requested)
            || state.servicer == Servicer::Bound(thread)
        {
            state.servicer = Servicer::None;
        }
        kick(&process, &wl, state);
        return None;
    }
    state.servicer = Servicer::Bound(thread);
    drop(state);
    let id_slot = kevent_list - WORKLOOP_ID_SIZE;
    let data_buf = id_slot - WQ_KEVENT_DATA_SIZE;
    let mut available = WQ_KEVENT_DATA_SIZE;
    let mut list = Vec::with_capacity(events.len() * KEVENT_QOS_SIZE);
    for (mut e, receive) in events.iter().copied() {
        if let Some(options) = receive {
            available = crate::kevent::receive(k, &mut e, options, data_buf, available);
        }
        list.extend_from_slice(&e);
    }
    k.process
        .fds
        .lock()
        .unwrap()
        .knotes_to_guest(&mut list, KEVENT_QOS_SIZE);
    let copied =
        copy_out(k, id_slot, &id.to_le_bytes()).is_ok() && copy_out(k, kevent_list, &list).is_ok();
    // An ending thread never reaches guest code, and its stack may be gone.
    if !copied && !k.control.is_ending() {
        eprintln!("[hv] could not deliver workloop events");
    }
    Some(crate::kevent::Delivery {
        kevent_list,
        count: events.len(),
        data_top: data_buf + available,
    })
}

/// Wake every thread waiting on a sync knote of `process`, to see that it is ending.
pub fn wake_all(process: &Process) {
    let workloops: Vec<_> = process
        .workloops
        .table
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();
    for wl in workloops {
        let _state = wl.lock();
        wl.woken.notify_all();
    }
}

/// Stop the host kqueue's watcher, so it lets go of the process.
pub fn stop_watcher(process: &Process) {
    if let Some(kq) = process.workloops.host.lock().unwrap().take() {
        crate::kevent::trigger_stop(kq.fd.as_raw_fd());
    }
}

/// Unbind the workloop from thread `thread`, which stopped servicing it.
pub fn release(process: &Arc<Process>, id: u64, thread: u32) {
    let Some(wl) = process.workloops.get(id) else {
        return;
    };
    let mut state = wl.lock();
    if state.servicer == Servicer::Bound(thread) {
        state.servicer = Servicer::None;
    }
    kick(process, &wl, state);
}

/// `kqueue_workloop_ctl` commands.
const KQ_WORKLOOP_CREATE: u64 = 1;
const KQ_WORKLOOP_DESTROY: u64 = 2;
/// `kqueue_workloop_params` flags, and its layout: version and flags
/// words, the id, then the scheduling words.
const KQ_WORKLOOP_CREATE_SCHED_PRI: u32 = 0x01;
const KQ_WORKLOOP_CREATE_SCHED_POL: u32 = 0x02;
const KQ_WORKLOOP_CREATE_CPU_PERCENT: u32 = 0x04;
const KQ_WORKLOOP_SCHED_FLAGS: u32 =
    KQ_WORKLOOP_CREATE_SCHED_PRI | KQ_WORKLOOP_CREATE_SCHED_POL | KQ_WORKLOOP_CREATE_CPU_PERCENT;
const PARAMS_FLAGS: usize = 4;
const PARAMS_ID: usize = 8;
const PARAMS_SIZE: usize = 32;

/// `kqueue_workloop_ctl(cmd, options, params, size)`: make a workloop that
/// lives until destroyed, with scheduling parameters, as libdispatch does
/// for workloops given scheduler attributes.
pub(crate) fn workloop_ctl(k: &mut Kernel, a: &Args) -> SysResult {
    let (cmd, options, params, size) = (a.x[0], a.x[1], a.x[2], a.x[3] as usize);
    if options != 0 || size < PARAMS_ID + 8 {
        return Err(libc::EINVAL);
    }
    let params = copy_in(k, params, size.min(PARAMS_SIZE))?;
    let flags = u32_at(&params, PARAMS_FLAGS);
    let id = u64_at(&params, PARAMS_ID);
    let process = k.process.clone();
    let exists = process.workloops.get(id).is_some();
    match cmd {
        KQ_WORKLOOP_CREATE => {
            if flags & !KQ_WORKLOOP_SCHED_FLAGS != 0 {
                eprintln!("[hv] unimplemented kqueue_workloop_ctl flags {flags:#x}");
                return Err(libc::ENOTSUP);
            }
            if exists {
                return Err(libc::EEXIST);
            }
            // FIXME (ACCURACY): the scheduling priority, policy and CPU
            // limit are not applied to the threads servicing the workloop.
            process
                .workloops
                .with_live(id, |_, mut state| state.created = true);
            Ok((0, 0))
        }
        KQ_WORKLOOP_DESTROY => process.workloops.with_live(id, |wl, mut state| {
            if !state.created {
                process.workloops.release_if_idle(wl, &mut state);
                return Err(libc::EINVAL);
            }
            state.created = false;
            process.workloops.release_if_idle(wl, &mut state);
            Ok((0, 0))
        }),
        _ => Err(libc::EINVAL),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: u64 = 0x1000;
    const STATE_WORD: u64 = 0x2000;
    const EVFILT_TIMER: i16 = -7;
    const QOS_DEFAULT: u32 = 0x1000;
    const ME: u32 = 0x103;
    const OTHER: u32 = 0x207;

    /// A change to the knote of `ident`, expecting the state word to be `expected`.
    fn change(ident: u64, flags: u16, fflags: u32, expected: Option<u64>) -> Event {
        let mut c = [0; KEVENT_QOS_SIZE];
        put(&mut c, KEV_IDENT, &ident.to_le_bytes());
        put(&mut c, KEV_FILTER, &EVFILT_WORKLOOP.to_le_bytes());
        put(&mut c, KEV_FLAGS, &flags.to_le_bytes());
        put(&mut c, KEV_QOS, &QOS_DEFAULT.to_le_bytes());
        put(&mut c, KEV_FFLAGS, &fflags.to_le_bytes());
        if let Some(expected) = expected {
            put(&mut c, EXT_WL_ADDR, &STATE_WORD.to_le_bytes());
            put(&mut c, EXT_WL_MASK, &u64::MAX.to_le_bytes());
            put(&mut c, EXT_WL_VALUE, &expected.to_le_bytes());
        }
        c
    }

    /// Apply `c` as thread `caller` while the state word holds `word`.
    fn touch(state: &mut State, word: u64, mut c: Event, caller: u32) -> Result<Outcome, i32> {
        apply_workloop(&|_| Ok(word), ID, state, &mut c, caller)
    }

    fn sync_wait(thread: u32) -> Event {
        change(thread.into(), EV_ADD | EV_DISABLE, NOTE_WL_SYNC_WAIT, None)
    }

    fn sync_end(thread: u32, expected: Option<u64>) -> Event {
        let fflags = NOTE_WL_SYNC_WAKE | NOTE_WL_END_OWNERSHIP;
        change(thread.into(), EV_DELETE | EV_ENABLE, fflags, expected)
    }

    fn discover(thread: u32, extra: u32) -> Event {
        let fflags = NOTE_WL_SYNC_WAKE | NOTE_WL_DISCOVER_OWNER | extra;
        let expected = Some(thread.into());
        change(thread.into(), EV_ADD | EV_DISABLE, fflags, expected)
    }

    fn thread_request(extra: u32, expected: Option<u64>) -> Event {
        let fflags = NOTE_WL_THREAD_REQUEST | extra;
        change(ID, EV_ADD | EV_ENABLE, fflags, expected)
    }

    fn waits(thread: u32) -> Result<Outcome, i32> {
        Ok(Outcome::Wait((thread.into(), 0)))
    }

    #[test]
    fn hidden_stale_wake_does_not_wake_the_next_wait() {
        let mut state = State::default();
        let stale = discover(ME, NOTE_WL_IGNORE_ESTALE);
        assert_eq!(touch(&mut state, 0, stale, OTHER), Ok(Outcome::Done));
        assert!(state.knotes.is_empty());
        assert_eq!(state.owner, None);
        assert_eq!(touch(&mut state, 0, sync_wait(ME), ME), waits(ME));
    }

    #[test]
    fn wake_before_the_wait_is_kept() {
        let mut state = State::default();
        let wake = discover(ME, 0);
        assert_eq!(touch(&mut state, ME.into(), wake, OTHER), Ok(Outcome::Done));
        assert_eq!(state.owner, Some(ME));
        assert_eq!(touch(&mut state, 0, sync_wait(ME), ME), Ok(Outcome::Done));
    }

    #[test]
    fn wait_after_the_knote_is_deleted_waits_again() {
        let mut state = State::default();
        touch(&mut state, ME.into(), discover(ME, 0), OTHER).unwrap();
        touch(&mut state, 0, sync_end(ME, None), ME).unwrap();
        assert_eq!(state.owner, None);
        assert_eq!(touch(&mut state, 0, sync_wait(ME), ME), waits(ME));
    }

    #[test]
    fn stale_change_still_ends_ownership() {
        let mut state = State::default();
        touch(&mut state, ME.into(), discover(ME, 0), OTHER).unwrap();
        let end = sync_end(ME, Some(1));
        assert_eq!(touch(&mut state, 2, end, ME), Err(libc::ESTALE));
        assert_eq!(state.owner, None);
        assert!(state.knotes.contains_key(&(ME.into(), 0)));
    }

    #[test]
    fn only_the_owner_ends_ownership() {
        let mut state = State::default();
        touch(&mut state, OTHER.into(), discover(OTHER, 0), ME).unwrap();
        touch(&mut state, 0, sync_wait(ME), ME).unwrap();
        touch(&mut state, 0, sync_end(ME, None), ME).unwrap();
        assert_eq!(state.owner, Some(OTHER));
    }

    #[test]
    fn servicer_is_not_tracked_as_owner() {
        let mut state = State {
            servicer: Servicer::Bound(ME),
            ..State::default()
        };
        touch(&mut state, ME.into(), discover(ME, 0), OTHER).unwrap();
        assert_eq!(state.owner, None);
    }

    #[test]
    fn owned_workloop_without_knotes_is_idle() {
        let mut state = State {
            owner: Some(ME),
            ..State::default()
        };
        assert!(state.idle());
        state.callers = 1;
        assert!(!state.idle());
    }

    #[test]
    fn thread_request_waits_for_the_owner() {
        let mut state = State::default();
        touch(&mut state, ME.into(), discover(ME, 0), OTHER).unwrap();
        touch(&mut state, 0, thread_request(0, None), OTHER).unwrap();
        assert_eq!(state.needs_thread(), None);
        touch(&mut state, 0, sync_end(ME, None), ME).unwrap();
        assert_eq!(state.needs_thread(), Some(QOS_DEFAULT.into()));
    }

    #[test]
    fn hidden_stale_thread_request_does_not_fire() {
        let mut state = State::default();
        let stale = thread_request(NOTE_WL_IGNORE_ESTALE, Some(1));
        assert_eq!(touch(&mut state, 2, stale, ME), Ok(Outcome::Done));
        assert!(state.idle());
    }

    #[test]
    fn disabled_thread_request_fires_once_enabled() {
        let mut state = State::default();
        let fflags = NOTE_WL_THREAD_REQUEST;
        let disabled = change(ID, EV_ADD | EV_DISABLE, fflags, None);
        touch(&mut state, 0, disabled, ME).unwrap();
        assert_eq!(state.needs_thread(), None);
        touch(&mut state, 0, change(ID, EV_ENABLE, fflags, None), ME).unwrap();
        assert!(state.needs_thread().is_some());
    }

    #[test]
    fn second_thread_request_is_refused() {
        let mut state = State::default();
        touch(&mut state, 0, thread_request(0, None), ME).unwrap();
        let flags = EV_ADD | EV_ENABLE | EV_UDATA_SPECIFIC;
        let mut second = change(ID, flags, NOTE_WL_THREAD_REQUEST, None);
        put(&mut second, KEV_UDATA, &1u64.to_le_bytes());
        assert_eq!(touch(&mut state, 0, second, ME), Err(libc::EALREADY));
    }

    #[test]
    fn missing_knote_is_enoent_unless_also_added() {
        let mut state = State::default();
        let delete = sync_end(ME, None);
        assert_eq!(touch(&mut state, 0, delete, ME), Err(libc::ENOENT));
        let soft = change(ID, EV_ADD | EV_DELETE, NOTE_WL_THREAD_REQUEST, None);
        assert_eq!(touch(&mut state, 0, soft, ME), Ok(Outcome::Done));
    }

    #[test]
    fn workloop_outlives_its_last_knote_during_a_call() {
        let workloops = Workloops::default();
        let wl = workloops.begin_call(ID, 0).unwrap();
        workloops.release_if_idle(&wl, &mut wl.lock());
        assert!(workloops.get(ID).is_some());
        let must_not_exist = KEVENT_FLAG_DYNAMIC_KQ_MUST_NOT_EXIST;
        assert_eq!(
            workloops.begin_call(ID, must_not_exist).err(),
            Some(libc::EEXIST)
        );
        let mut state = wl.lock();
        state.callers -= 1;
        workloops.release_if_idle(&wl, &mut state);
        let must_exist = KEVENT_FLAG_DYNAMIC_KQ_MUST_EXIST;
        assert_eq!(
            workloops.begin_call(ID, must_exist).err(),
            Some(libc::ENOENT)
        );
    }

    fn test_kqueue() -> HostKqueue {
        // SAFETY: kqueue() returns a new descriptor, owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(libc::kqueue()) };
        HostKqueue {
            fd,
            routes: Mutex::default(),
            next_token: AtomicU64::new(1),
        }
    }

    /// Arm (with `EV_ADD`) or delete a oneshot timer that fires at once.
    fn timer(kq: &HostKqueue, state: &mut State, flags: u16) -> Result<(), i32> {
        let mut c = change(1, flags | EV_ONESHOT, 0, None);
        put(&mut c, KEV_FILTER, &EVFILT_TIMER.to_le_bytes());
        apply_host_knote(kq, ID, state, &c, c)
    }

    /// The token of the next event to fire.
    fn next_fired(kq: &HostKqueue) -> u64 {
        let mut e = [0; KEVENT_QOS_SIZE];
        assert_eq!(host_kevent(kq.fd.as_raw_fd(), &[], &mut e, 0), Ok(1));
        u64_at(&e, KEV_UDATA)
    }

    #[test]
    fn oneshot_fired_but_not_delivered_can_be_deleted() {
        let (kq, mut state) = (test_kqueue(), State::default());
        timer(&kq, &mut state, EV_ADD).unwrap();
        let token = next_fired(&kq);
        state.events.push_back((token, [0; KEVENT_QOS_SIZE], None));
        assert_eq!(timer(&kq, &mut state, EV_DELETE), Ok(()));
        assert!(state.idle());
    }

    #[test]
    fn rearmed_oneshot_is_not_ended_by_its_earlier_firing() {
        let (kq, mut state) = (test_kqueue(), State::default());
        timer(&kq, &mut state, EV_ADD).unwrap();
        let earlier = next_fired(&kq);
        timer(&kq, &mut state, EV_ADD).unwrap();
        let later = next_fired(&kq);
        assert_ne!(earlier, later);
        let routes = kq.routes.lock().unwrap();
        assert!(routes.contains_key(&later) && !routes.contains_key(&earlier));
    }
}
