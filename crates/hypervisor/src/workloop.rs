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
    /// A thread request that fired and has not been delivered.
    active: bool,
}

impl Knote {
    fn command(&self) -> u32 {
        self.sfflags & NOTE_WL_COMMANDS_MASK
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

#[derive(Default)]
struct State {
    knotes: HashMap<Key, Knote>,
    /// The thread draining the queue outside a servicing thread, by port.
    owner: Option<u32>,
    servicer: Servicer,
    /// Errors from the bound thread's last return: its next delivery.
    errors: Vec<Event>,
    /// Host knotes, by the token they are registered under.
    host_knotes: HashMap<HostKey, u64>,
    /// Their fired events, with the token each fired for and the receive
    /// options of a Mach port knote that receives on delivery.
    events: VecDeque<(u64, Event, Option<u32>)>,
    /// Made by `KQ_WORKLOOP_CREATE`, so kept until `KQ_WORKLOOP_DESTROY`.
    created: bool,
    /// Removed from the table; a caller holding it must look again.
    dead: bool,
}

impl State {
    fn idle(&self) -> bool {
        !self.created
            && self.knotes.is_empty()
            && self.host_knotes.is_empty()
            && self.events.is_empty()
            && self.owner.is_none()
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
            .find(|kn| kn.active)
            .map(|kn| u64::from(kn.qos))
            .or_else(|| {
                self.events
                    .front()
                    .map(|(_, e, _)| u64::from(u32_at(e, KEV_QOS)))
            })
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
                .or_insert_with(|| {
                    Arc::new(Workloop {
                        id,
                        state: Mutex::default(),
                        woken: Condvar::new(),
                    })
                })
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

/// Register, change or delete a knote of another filter on workloop `id`.
fn apply_host(process: &Arc<Process>, id: u64, state: &mut State, c: &Event) -> Result<(), i32> {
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
    let kq = host_kqueue(process)?;
    let token = match state.host_knotes.get(&key) {
        Some(&token) => token,
        None if flags & EV_ADD == 0 => return Err(libc::ENOENT),
        None => kq.next_token.fetch_add(1, Ordering::Relaxed),
    };
    let mut change = *c;
    process
        .fds
        .lock()
        .unwrap()
        .knotes_to_host(&mut change, KEVENT_QOS_SIZE)?;
    put(
        &mut change,
        KEV_FLAGS,
        &(flags | EV_UDATA_SPECIFIC).to_le_bytes(),
    );
    put(&mut change, KEV_UDATA, &token.to_le_bytes());
    if receive.is_some() {
        put(&mut change, KEV_FFLAGS, &0u32.to_le_bytes());
    }
    let mut error = [0; KEVENT_QOS_SIZE];
    // Held from before the knote can fire until its route is known: the
    // watcher drops an event without one.
    let mut routes = kq.routes.lock().unwrap();
    let n = host_kevent(
        kq.fd.as_raw_fd(),
        &change,
        &mut error,
        KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS,
    )?;
    if n == 1 && u64_at(&error, KEV_DATA) != 0 {
        return Err(u64_at(&error, KEV_DATA) as i32);
    }
    if flags & EV_DELETE != 0 {
        state.host_knotes.remove(&key);
        routes.remove(&token);
        // A deleted knote's events are never delivered.
        state.events.retain(|&(t, _, _)| t != token);
    } else if flags & EV_ADD != 0 {
        state.host_knotes.insert(key, token);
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
            if state.host_knotes.get(&route.key) != Some(&token) {
                continue;
            }
            let flags = u16_at(&e, KEV_FLAGS);
            if flags & EV_ONESHOT != 0 && flags & EV_DISPATCH2 != EV_DISPATCH2 {
                // Firing drops a oneshot knote.
                state.host_knotes.remove(&route.key);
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

/// `filt_wlupdate`: compare the state word with what the change expects and
/// apply its ownership update, made by the thread with port `caller`.
/// Writes the value found into the change.
fn update(k: &Kernel, state: &mut State, c: &mut Event, caller: u32) -> Result<(), i32> {
    let fflags = u32_at(c, KEV_FFLAGS);
    let addr = u64_at(c, EXT_WL_ADDR);
    // Only the owner can end its ownership: a waiter it handed the queue to
    // may already own it.
    let mut new_owner = if fflags & NOTE_WL_END_OWNERSHIP != 0 && state.owner == Some(caller) {
        None
    } else {
        state.owner
    };
    if addr != 0 {
        let value = read_state_word(k, addr)?;
        let (mask, expected) = (u64_at(c, EXT_WL_MASK), u64_at(c, EXT_WL_VALUE));
        put(c, EXT_WL_VALUE, &value.to_le_bytes());
        if value & mask != expected & mask {
            return Err(libc::ESTALE);
        }
        if fflags & NOTE_WL_DISCOVER_OWNER != 0 {
            let name = value as u32 & !PORT_NAME_LOW_BITS;
            if name != 0 {
                // FIXME (ACCURACY): xnu fails with EOWNERDEAD when the name
                // is not a thread of the task.
                new_owner = Some(name | PORT_NAME_LOW_BITS);
            }
        }
    }
    // A servicing thread is never also tracked as the owner.
    if let Servicer::Bound(thread) = state.servicer
        && new_owner == Some(thread)
    {
        new_owner = None;
    }
    state.owner = new_owner;
    Ok(())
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

/// `filt_wlattach`'s checks on a new knote.
fn validate_new(id: u64, c: &[u8]) -> Result<(), i32> {
    let (ident, flags, fflags) = (
        u64_at(c, KEV_IDENT),
        u16_at(c, KEV_FLAGS),
        u32_at(c, KEV_FFLAGS),
    );
    match fflags & NOTE_WL_COMMANDS_MASK {
        NOTE_WL_THREAD_REQUEST if ident != id => Err(libc::EINVAL),
        NOTE_WL_THREAD_REQUEST
            if u64::from(u32_at(c, KEV_QOS)) & PTHREAD_PRIORITY_QOS_CLASS_MASK == 0 =>
        {
            Err(libc::ERANGE)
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
enum Outcome {
    Done,
    /// Park until the sync knote `Key` is woken or dropped.
    Wait(Key),
}

/// Apply one `EVFILT_WORKLOOP` change (`kevent_register` with the filter's
/// attach, touch and drop). Errors leave the knote as it was.
fn apply(
    k: &Kernel,
    id: u64,
    state: &mut State,
    c: &mut Event,
    caller: u32,
) -> Result<Outcome, i32> {
    if u16_at(c, KEV_FILTER) as i16 != EVFILT_WORKLOOP {
        return apply_host(&k.process, id, state, c).map(|()| Outcome::Done);
    }
    let key = key_of(c);
    let (flags, fflags) = (u16_at(c, KEV_FLAGS), u32_at(c, KEV_FFLAGS));
    let ignore_stale = |e: i32| {
        if e == libc::ESTALE && fflags & NOTE_WL_IGNORE_ESTALE != 0 {
            Ok(Outcome::Done)
        } else {
            Err(e)
        }
    };
    let Some(kn) = state.knotes.get(&key).cloned() else {
        if flags & EV_ADD == 0 {
            return Err(libc::ENOENT);
        }
        if flags & EV_DELETE != 0 {
            // Adding and deleting at once only means "make sure it is gone".
            return Ok(Outcome::Done);
        }
        validate_new(id, c)?;
        let stale = match update(k, state, c, caller) {
            Ok(()) => false,
            Err(libc::ESTALE) if fflags & NOTE_WL_IGNORE_ESTALE != 0 => true,
            Err(e) => return Err(e),
        };
        let command = fflags & NOTE_WL_COMMANDS_MASK;
        let mut kn = Knote {
            flags: flags & !EV_ADD,
            sfflags: fflags,
            qos: u32_at(c, KEV_QOS),
            udata: u64_at(c, KEV_UDATA),
            ext: core::array::from_fn(|i| u64_at(c, KEV_EXT + 8 * i)),
            active: false,
        };
        if command == NOTE_WL_THREAD_REQUEST {
            // Delivering consumes the request; only a touch renews it.
            kn.flags |= EV_CLEAR;
            kn.active = !stale && flags & EV_DISABLE == 0;
        }
        let waits = command == NOTE_WL_SYNC_WAIT && !stale && kn.holds_waiter();
        state.knotes.insert(key, kn);
        return Ok(if waits {
            Outcome::Wait(key)
        } else {
            Outcome::Done
        });
    };
    validate_existing(&kn, c)?;
    if flags & EV_DELETE != 0 {
        if let Err(e) = update(k, state, c, caller) {
            // The change comes back as a deletion that did not happen.
            put(c, KEV_FLAGS, &(flags & !EV_ADD).to_le_bytes());
            return ignore_stale(e);
        }
        // Dropping a waiter's knote wakes it.
        state.knotes.remove(&key);
        return Ok(Outcome::Done);
    }
    if let Err(e) = update(k, state, c, caller) {
        return ignore_stale(e);
    }
    let kn = state.knotes.get_mut(&key).unwrap();
    kn.sfflags = (kn.sfflags & !NOTE_WL_UPDATES_MASK) | fflags;
    kn.ext = core::array::from_fn(|i| u64_at(c, KEV_EXT + 8 * i));
    if fflags & NOTE_WL_UPDATE_QOS != 0 {
        kn.qos = u32_at(c, KEV_QOS);
    }
    if flags & EV_DISABLE != 0 {
        kn.flags = (kn.flags & !EV_ENABLE) | EV_DISABLE;
        kn.active = false;
    } else if flags & EV_ENABLE != 0 {
        kn.flags = (kn.flags & !EV_DISABLE) | EV_ENABLE;
    }
    let command = fflags & NOTE_WL_COMMANDS_MASK;
    if command == NOTE_WL_THREAD_REQUEST && kn.flags & EV_DISABLE == 0 {
        kn.active = true;
    }
    Ok(if command == NOTE_WL_SYNC_WAIT && kn.holds_waiter() {
        Outcome::Wait(key)
    } else {
        Outcome::Done
    })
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
    let exists = k.process.workloops.get(id).is_some();
    if flags & KEVENT_FLAG_DYNAMIC_KQ_MUST_EXIST != 0 && !exists {
        return Err(libc::ENOENT);
    }
    if flags & KEVENT_FLAG_DYNAMIC_KQ_MUST_NOT_EXIST != 0 && exists {
        return Err(libc::EEXIST);
    }
    let mut changes = copy_in(k, a.x[1], nchanges * KEVENT_QOS_SIZE)?;
    let process = k.process.clone();
    // SAFETY: names this host thread, which runs the guest thread, without a new reference.
    let caller = unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) };
    let control = k.control.clone();
    let mut errors = Vec::new();
    for c in changes.chunks_mut(KEVENT_QOS_SIZE) {
        let c: &mut Event = c.try_into().unwrap();
        let (wl, outcome) = process.workloops.with_live(id, |wl, mut state| {
            let outcome = apply(k, id, &mut state, c, caller);
            // The same call may have just asked for the thread that will wake it.
            kick(&process, wl, state);
            (wl.clone(), outcome)
        });
        wl.woken.notify_all();
        match outcome {
            Ok(Outcome::Done) => {}
            Ok(Outcome::Wait(key)) => crate::workq::blocking(k, |_| {
                let state = wl
                    .woken
                    .wait_while(wl.lock(), |s| {
                        s.knotes.get(&key).is_some_and(Knote::holds_waiter) && !control.is_ending()
                    })
                    .unwrap();
                kick(&process, &wl, state);
            }),
            Err(errno) => {
                set_error(c, errno);
                errors.push(*c);
            }
        }
    }
    // Errors are events while there is room for them, as `kevent_register`'s
    // caller reports them; one that does not fit fails the call.
    if errors.len() > nevents {
        return Err(u64_at(&errors[nevents], KEV_DATA) as i32);
    }
    copy_out(k, a.x[3], &errors.concat())?;
    Ok((errors.len() as u64, 0))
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
    let mut events: Vec<(Event, Option<u32>)> = std::mem::take(&mut state.errors)
        .into_iter()
        .map(|e| (e, None))
        .collect();
    if events.is_empty() && state.owner.is_none() {
        for (&(ident, _), kn) in state.knotes.iter_mut() {
            if kn.active && events.len() < WQ_KEVENT_LIST_LEN {
                kn.active = false;
                events.push((kn.event(ident), None));
            }
        }
        let room = WQ_KEVENT_LIST_LEN - events.len();
        let take = state.events.len().min(room);
        events.extend(state.events.drain(..take).map(|(_, e, r)| (e, r)));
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

/// Unbind the workloop from thread `thread`, which stopped servicing it.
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
