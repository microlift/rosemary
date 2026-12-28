use libc::os::fd::OwnedFd;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use super::kern::*;
use super::wire::{Address, Receiver};

/// `mach_port_name_t`, and the two values that are not names.
pub type Name = u32;
pub const MACH_PORT_NULL: Name = 0;
pub const MACH_PORT_DEAD: Name = !0;

/// `MACH_PORT_RIGHT_*`, in the order `<mach/port.h>` declares them. Send is
/// zero, which is the one worth reading twice - `mach_port_allocate` is nearly
/// always called with `1`.
pub const RIGHT_SEND: u32 = 0;
pub const RIGHT_RECEIVE: u32 = 1;
pub const RIGHT_SEND_ONCE: u32 = 2;
pub const RIGHT_PORT_SET: u32 = 3;
pub const RIGHT_DEAD_NAME: u32 = 4;

/// `MACH_PORT_TYPE(right)`, which is `1 << (right + 16)`.
pub const fn type_of(right: u32) -> u32 {
    1 << (right + 16)
}

/// The names that exist before anything is allocated.
///
/// Fixed rather than drawn from the counter so that `mach_task_self_` can be a
/// constant: it is a *data* import, bound before a line of guest code runs, and
/// a data import that read zero is the segfault this whole directory exists to
/// stop.
pub const TASK_SELF: Name = 0x103;
pub const HOST_SELF: Name = 0x203;
pub const BOOTSTRAP: Name = 0x303;
/// The two clock services `host_get_clock_service` hands out. Fixed because
/// every caller asking for the same clock gets the same port on a real system.
pub const SYSTEM_CLOCK: Name = 0x403;
pub const CALENDAR_CLOCK: Name = 0x503;
/// The one processor set there is, by its name port and its control port.
/// `host_processor_sets` hands out the first and `host_processor_set_priv`
/// turns it into the second, which is what enumerates tasks.
pub const PSET_NAME: Name = 0x603;
pub const PSET_CONTROL: Name = 0x703;
/// The first name [`allocate`] hands out. Above the fixed ones, and stepped by
/// four the way a real space's names are, so a caller that assumes a name is
/// not a small integer is not surprised.
const FIRST_DYNAMIC: Name = 0x1003;

/// What a name refers to.
pub enum Right {
    /// The receiving end. Held by `Arc` because a port set names its members and
    /// a receive in progress must keep the socket alive.
    ///
    /// `send_refs` are the user references of send rights to the same port,
    /// which Mach keeps under the receive right's name.
    /// FIXME (ACCURACY): they make no claim, so they never count as senders
    /// for no-senders notifications.
    Receive { port: Arc<Receiver>, send_refs: u32 },
    /// A send right: the address of somebody else's receive right, and the user
    /// reference count Mach makes the caller balance.
    ///
    /// `claim` is what makes this right count as a sender: an open connection to
    /// the port's listener, closed when the name is, or when this process exits.
    /// `None` when the port could not be reached, which reports no senders
    /// changes for it.
    Send {
        address: Address,
        refs: u32,
        claim: Option<OwnedFd>,
        /// Who is to be told when the port is gone.
        death: Option<super::senders::DeathRequest>,
    },
    /// A send-once right, which is destroyed by the message that uses it.
    SendOnce { address: Address },
    /// A port set, which has no queue of its own - only members.
    Set(Vec<Name>),
    /// A right whose port has been destroyed.
    Dead { refs: u32 },
    /// A Mach semaphore, which is named out of the same space and is not a port.
    Semaphore(Arc<super::sync::Semaphore>),
    /// A send right to a named memory entry, from `mach_make_memory_entry_64`.
    Memory {
        entry: Arc<super::entry::Entry>,
        refs: u32,
    },
    /// A send right to an open file, from `fileport_makeport`.
    File { file: Arc<OwnedFd>, refs: u32 },
    /// A send right to a task: another guest's, from `task_for_pid`, by its
    /// guest pid. Every question about the task goes to the process server,
    /// and every change to it to the task itself through the server.
    ///
    /// `image` is the process server's for the image the right was made for:
    /// an `exec` makes a new task on Darwin, and this right dies with the old
    /// one. Zero where there is no server to number images.
    Task { pid: i32, image: u64, refs: u32 },
    /// A send right to a thread of some task, by its host thread id.
    Thread { pid: i32, tid: i32, refs: u32 },
    /// A name this runtime answers for without a port behind it: the task, the
    /// host, the bootstrap server, a clock, the processor set.
    Special,
}

impl Right {
    fn type_bits(&self) -> u32 {
        match self {
            Right::Receive { send_refs, .. } => match send_refs {
                0 => type_of(RIGHT_RECEIVE),
                _ => type_of(RIGHT_RECEIVE) | type_of(RIGHT_SEND),
            },
            Right::Send { .. } => type_of(RIGHT_SEND),
            Right::SendOnce { .. } => type_of(RIGHT_SEND_ONCE),
            Right::Set(_) => type_of(RIGHT_PORT_SET),
            Right::Dead { .. } => type_of(RIGHT_DEAD_NAME),
            // Neither is a port right. A caller asking after one is asking about
            // something this host does not model, and `mach_port_type` reports
            // it as a send right because that is what the task and host ports
            // are on a real system.
            Right::Semaphore(_) | Right::Special => type_of(RIGHT_SEND),
            Right::Task { .. }
            | Right::Thread { .. }
            | Right::Memory { .. }
            | Right::File { .. } => type_of(RIGHT_SEND),
        }
    }
}

pub(super) struct Space {
    names: HashMap<Name, Right>,
    next: Name,
}

fn space() -> &'static RwLock<Space> {
    static SPACE: std::sync::OnceLock<RwLock<Space>> = std::sync::OnceLock::new();
    SPACE.get_or_init(|| {
        let mut names = HashMap::new();
        names.insert(TASK_SELF, Right::Special);
        names.insert(HOST_SELF, Right::Special);
        names.insert(BOOTSTRAP, Right::Special);
        names.insert(SYSTEM_CLOCK, Right::Special);
        names.insert(CALENDAR_CLOCK, Right::Special);
        names.insert(PSET_NAME, Right::Special);
        names.insert(PSET_CONTROL, Right::Special);
        RwLock::new(Space {
            names,
            next: FIRST_DYNAMIC,
        })
    })
}

/// A guard on the names. Its thread cannot be suspended meanwhile: whoever
/// suspended it needs the names to read its state and to resume it.
struct Held<G> {
    // Dropped in this order: the lock goes before the thread can be stopped.
    guard: G,
    _running: super::thread::KeepRunning,
}

impl<G: Deref<Target = Space>> Deref for Held<G> {
    type Target = Space;

    fn deref(&self) -> &Space {
        &self.guard
    }
}

impl<G: DerefMut<Target = Space>> DerefMut for Held<G> {
    fn deref_mut(&mut self) -> &mut Space {
        &mut self.guard
    }
}

fn read() -> Held<RwLockReadGuard<'static, Space>> {
    let running = super::thread::KeepRunning::new();
    Held {
        guard: space().read().unwrap_or_else(|e| e.into_inner()),
        _running: running,
    }
}

fn write() -> Held<RwLockWriteGuard<'static, Space>> {
    let running = super::thread::KeepRunning::new();
    Held {
        guard: space().write().unwrap_or_else(|e| e.into_inner()),
        _running: running,
    }
}

pub(super) fn with<R>(f: impl FnOnce(&mut Space) -> R) -> R {
    let mut guard = write();
    f(&mut guard)
}

/// Put `right` in the table under a fresh name.
pub fn insert(right: Right) -> Name {
    with(|space| {
        let name = space.next;
        space.next = space.next.wrapping_add(4);
        space.names.insert(name, right);
        name
    })
}

/// The address a send or send-once right names, and whether it was send-once.
///
/// A send-once right is *not* consumed here: a message that fails to send has
/// not used it, so [`super::msg`] consumes it only once the datagram is away.
pub fn destination(name: Name) -> Result<(Address, bool), i32> {
    let guard = read();
    match guard.names.get(&name) {
        Some(Right::Send { address, .. }) => Ok((*address, false)),
        Some(Right::SendOnce { address }) => Ok((*address, true)),
        // A receive right is a legal destination: a task can send to itself.
        Some(Right::Receive { port, .. }) => Ok((port.address(), false)),
        Some(Right::Dead { .. }) => Err(MACH_SEND_INVALID_DEST),
        Some(_) => Err(MACH_SEND_INVALID_RIGHT),
        None => Err(MACH_SEND_INVALID_DEST),
    }
}

/// The receive right `name` refers to.
pub fn receiver(name: Name) -> Option<Arc<Receiver>> {
    let guard = read();
    match guard.names.get(&name) {
        Some(Right::Receive { port, .. }) => Some(port.clone()),
        _ => None,
    }
}

/// Look at whatever `name` refers to, without copying it out.
pub fn with_right<R>(name: Name, f: impl FnOnce(&Right) -> R) -> Option<R> {
    let guard = read();
    guard.names.get(&name).map(f)
}

/// The members of a port set, or `None` if `name` is not one.
pub fn members(name: Name) -> Option<Vec<Name>> {
    let guard = read();
    match guard.names.get(&name) {
        Some(Right::Set(members)) => Some(members.clone()),
        _ => None,
    }
}

/// The address a right names, whatever kind it is - for a descriptor that has
/// to be encoded without regard to what the caller is doing with it.
pub fn address_of(name: Name) -> Option<Address> {
    let guard = read();
    match guard.names.get(&name) {
        Some(Right::Receive { port, .. }) => Some(port.address()),
        Some(Right::Send { address, .. }) | Some(Right::SendOnce { address }) => Some(*address),
        _ => None,
    }
}

/// Take a receive right out of the space so its descriptor can be sent
/// elsewhere - `MACH_MSG_TYPE_MOVE_RECEIVE`.
///
/// Fails when something else still holds the port: a member of a port set, or a
/// receive in progress on another thread. Mach would refuse the same move for
/// the same reason, and moving it anyway would leave this process reading a
/// socket another process now owns.
pub fn move_receive(name: Name) -> Result<Receiver, i32> {
    // The send rights under the same name stay behind, as a plain send right
    // that now has to claim the port like any other sender's.
    let taken = with(|space| match space.names.remove(&name) {
        Some(Right::Receive { port, send_refs }) => {
            if send_refs > 0 {
                let left = Right::Send {
                    address: port.address(),
                    refs: send_refs,
                    claim: super::wire::claim(port.address()),
                    death: None,
                };
                space.names.insert(name, left);
            }
            Some((port, send_refs))
        }
        Some(other) => {
            space.names.insert(name, other);
            None
        }
        None => None,
    });
    let Some((port, send_refs)) = taken else {
        return Err(MACH_SEND_INVALID_RIGHT);
    };
    match Arc::try_unwrap(port) {
        Ok(port) => Ok(port),
        Err(port) => {
            // Put it back: the caller still holds the right it asked to move.
            with(|space| space.names.insert(name, Right::Receive { port, send_refs }));
            Err(MACH_SEND_INVALID_RIGHT)
        }
    }
}

/// Add a send right for `address`, reusing an existing name for the same port.
///
/// Reuse is what Mach does and what callers depend on: two messages carrying a
/// send right to the same port arrive naming the same integer, and a client that
/// compares them - a crash reporter deciding whether it already knows this
/// sender - would otherwise see two ports where there is one.
pub fn insert_send(address: Address) -> Name {
    insert_send_with(address, None)
}

/// [`insert_send`] for a right that arrived with its claim, which is the one
/// that was made when it was sent and so kept the port's count up while the
/// message was in flight.
pub fn insert_send_with(address: Address, carried: Option<OwnedFd>) -> Name {
    with(|space| {
        for (name, right) in space.names.iter_mut() {
            if let Right::Send {
                address: existing,
                refs,
                claim,
                ..
            } = right
                && *existing == address
            {
                *refs = refs.saturating_add(1);
                if claim.is_none() {
                    *claim = carried;
                }
                return *name;
            }
        }
        let claim = carried.or_else(|| super::wire::claim(address));
        let name = space.next;
        space.next = space.next.wrapping_add(4);
        space.names.insert(
            name,
            Right::Send {
                address,
                refs: 1,
                claim,
                death: None,
            },
        );
        name
    })
}

/// A send right to the task `pid` (a guest pid) at `image`, reusing the name
/// already held for it.
///
/// One name per task for the same reason as [`insert_send`]: `top` compares
/// what two calls handed back, and a task that answered to two names would be
/// two tasks. This task is always [`TASK_SELF`].
pub fn insert_task(pid: i32, image: u64) -> Name {
    if crate::process::host_pid(pid) == own_pid() {
        return TASK_SELF;
    }
    with(|space| {
        for (name, right) in space.names.iter_mut() {
            if let Right::Task {
                pid: held,
                image: held_image,
                refs,
            } = right
                && (*held, *held_image) == (pid, image)
            {
                *refs = refs.saturating_add(1);
                return *name;
            }
        }
        let name = space.next;
        space.next = space.next.wrapping_add(4);
        space.names.insert(
            name,
            Right::Task {
                pid,
                image,
                refs: 1,
            },
        );
        name
    })
}

/// The task `name` is a send right to, as `(guest pid, image)`: this one for
/// [`TASK_SELF`], or another guest's.
pub fn task_of(name: Name) -> Option<(i32, u64)> {
    if name == TASK_SELF {
        let pid = crate::process::guest_pid(own_pid());
        let image = crate::process::describe(pid).map_or(0, |p| p.image);
        return Some((pid, image));
    }
    let guard = read();
    match guard.names.get(&name) {
        Some(Right::Task { pid, image, .. }) => Some((*pid, *image)),
        _ => None,
    }
}

/// Which task an operation names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// This one, whose memory and threads the caller can reach directly.
    Local,
    /// Another guest, by its guest pid and the image the right was made for.
    Remote { pid: i32, image: u64 },
}

/// The task `name` is a right to, or what Darwin's MIG answers when it is not
/// one: `MACH_SEND_INVALID_DEST` for a name that holds nothing (or a dead
/// name), and `KERN_INVALID_ARGUMENT` for a right to something else.
pub fn target(name: Name) -> Result<Target, i32> {
    if name == TASK_SELF {
        return Ok(Target::Local);
    }
    let guard = read();
    match guard.names.get(&name) {
        Some(Right::Task { pid, image, .. }) => match crate::process::host_pid(*pid) == own_pid() {
            true => Ok(Target::Local),
            false => Ok(Target::Remote {
                pid: *pid,
                image: *image,
            }),
        },
        None | Some(Right::Dead { .. }) => Err(MACH_SEND_INVALID_DEST),
        Some(_) => Err(KERN_INVALID_ARGUMENT),
    }
}

/// The task behind `name` is gone - it exited, or `exec` replaced it - and
/// `name` is a dead name from now on, as the kernel makes it on Darwin.
pub fn task_died(name: Name) {
    with(|space| {
        if let Some(Right::Task { refs, .. }) = space.names.get(&name) {
            let refs = *refs;
            space.names.insert(name, Right::Dead { refs });
        }
    })
}

/// The port at `address` is gone, which makes the send right `name` a dead name
/// with one more reference: the notification that says so carries it.
pub fn port_died(name: Name, address: Address) {
    with(|space| {
        if let Some(Right::Send {
            address: held,
            refs,
            ..
        }) = space.names.get(&name)
            && *held == address
        {
            let refs = refs.saturating_add(1);
            space.names.insert(name, Right::Dead { refs });
        }
    })
}

/// A send right to thread `tid` of task `pid`, reusing a name already held.
pub fn insert_thread(pid: i32, tid: i32) -> Name {
    thread_name(pid, tid, true)
}

/// A borrowed thread name, as `pthread_mach_thread_np` returns.
pub fn borrow_thread(pid: i32, tid: i32) -> Name {
    thread_name(pid, tid, false)
}

fn thread_name(pid: i32, tid: i32, add_reference: bool) -> Name {
    with(|space| {
        for (name, right) in space.names.iter_mut() {
            if let Right::Thread {
                pid: held_pid,
                tid: held_tid,
                refs,
            } = right
                && (*held_pid, *held_tid) == (pid, tid)
            {
                if add_reference {
                    *refs = refs.saturating_add(1);
                }
                return *name;
            }
        }
        let name = space.next;
        space.next = space.next.wrapping_add(4);
        space
            .names
            .insert(name, Right::Thread { pid, tid, refs: 1 });
        name
    })
}

fn own_pid() -> i32 {
    crate::process::host_self()
}

/// The pid of the task `name` is a right to.
pub fn task_pid(name: Name) -> Option<i32> {
    if name == TASK_SELF {
        return Some(own_pid());
    }
    let guard = read();
    match guard.names.get(&name) {
        Some(Right::Task { pid, .. }) => Some(*pid),
        _ => None,
    }
}

/// The task and thread `name` is a right to.
///
/// Other hosts use a kernel thread id as the borrowed pthread port name.
pub fn thread_of(name: Name) -> Option<(i32, i32)> {
    {
        let guard = read();
        match guard.names.get(&name) {
            Some(Right::Thread { pid, tid, .. }) => return Some((*pid, *tid)),
            Some(_) => return None,
            None => {}
        }
    }
    let pid = own_pid();
    let tid = name as i32;
    starnix::process::has_thread(tid).then_some((pid, tid))
}

/// How many names the space holds, for `mach_port_space_basic_info`.
pub fn count() -> usize {
    read().names.len()
}

/// Add a send-once right, which is never shared with an existing name.
pub fn insert_send_once(address: Address) -> Name {
    insert(Right::SendOnce { address })
}

/// Add a receive right this process has just acquired.
pub fn insert_receive(port: Receiver) -> Name {
    insert(Right::Receive {
        port: Arc::new(port),
        send_refs: 0,
    })
}

/// Undo [`move_receive`]: the port goes back under the name it had, beside any
/// send rights left there.
pub fn restore_receive(name: Name, port: Receiver) {
    with(|space| {
        let send_refs = match space.names.get(&name) {
            Some(Right::Send { refs, .. }) => *refs,
            _ => 0,
        };
        let port = Arc::new(port);
        space.names.insert(name, Right::Receive { port, send_refs });
    });
}

/// Drop one user reference to `name`, removing it when the last one goes.
///
/// This is `mach_port_deallocate`'s whole behaviour and the tail of several
/// others, so it is spelled once.
fn release(space: &mut Space, name: Name) -> i32 {
    let Some(right) = space.names.get_mut(&name) else {
        return KERN_INVALID_NAME;
    };
    match right {
        Right::Send { refs, .. }
        | Right::Dead { refs }
        | Right::Task { refs, .. }
        | Right::Thread { refs, .. }
        | Right::Memory { refs, .. }
        | Right::File { refs, .. } => {
            *refs -= 1;
            if *refs == 0 {
                space.names.remove(&name);
            }
            KERN_SUCCESS
        }
        Right::SendOnce { .. } => {
            space.names.remove(&name);
            KERN_SUCCESS
        }
        // A send right sharing the receive right's name gives up a reference.
        Right::Receive { send_refs, .. } if *send_refs > 0 => {
            *send_refs -= 1;
            KERN_SUCCESS
        }
        // `mach_port_deallocate` on a receive right is an error on a real
        // system, and the mistake it catches - deallocating the port you are
        // about to listen on - is one worth still catching here.
        Right::Receive { .. } | Right::Set(_) => KERN_INVALID_RIGHT,
        Right::Semaphore(_) | Right::Special => KERN_SUCCESS,
    }
}

/// Remove `name` and everything behind it, whatever kind of right it is.
pub fn destroy(name: Name) -> i32 {
    with(|space| match space.names.remove(&name) {
        Some(Right::Set(members)) => {
            let _ = members;
            KERN_SUCCESS
        }
        Some(_) => KERN_SUCCESS,
        None => KERN_INVALID_NAME,
    })
}

/// The task a port call names, when it is another one: its pid and image.
/// `Err` for a name that is no task.
fn other_task(task: Name) -> Result<Option<(i32, u64)>, i32> {
    match target(task) {
        Ok(Target::Local) => Ok(None),
        Ok(Target::Remote { pid, image }) => Ok(Some((pid, image))),
        Err(_) => Err(KERN_INVALID_TASK),
    }
}

/// `kern_return_t mach_port_allocate(ipc_space_t, mach_port_right_t, mach_port_name_t *)`
///
/// # Safety
///
/// `out` is a writable `mach_port_name_t`.
pub unsafe extern "C" fn mach_port_allocate(task: Name, right: u32, out: *mut Name) -> i32 {
    if out.is_null() {
        return KERN_INVALID_ADDRESS;
    }
    match other_task(task) {
        Err(code) => return code,
        Ok(Some((pid, image))) => {
            let op = super::control::Op::Allocate { right };
            return match super::control::request(task, pid, image, op) {
                Ok(answer) if answer.result == KERN_SUCCESS => {
                    // SAFETY: the caller's `mach_port_name_t`.
                    unsafe { out.write(answer.name) };
                    KERN_SUCCESS
                }
                Ok(answer) => answer.result,
                Err(code) => code,
            };
        }
        Ok(None) => {}
    }
    let name = match right {
        RIGHT_RECEIVE => match Receiver::bind() {
            Ok(port) => insert_receive(port),
            Err(_) => return KERN_RESOURCE_SHORTAGE,
        },
        RIGHT_PORT_SET => insert(Right::Set(Vec::new())),
        // A dead name with no port behind it; Mach allows this and nothing this
        // runtime has met asks for it, but the alternative is answering an
        // unknown right with a receive right, which is a live port a caller
        // would then listen on.
        RIGHT_DEAD_NAME => insert(Right::Dead { refs: 1 }),
        _ => return KERN_INVALID_VALUE,
    };
    // SAFETY: the caller's `mach_port_name_t`.
    unsafe { out.write(name) };
    KERN_SUCCESS
}

/// `MPO_*`, the options of `mach_port_construct` that change what is made.
const MPO_INSERT_SEND_RIGHT: u32 = 0x10;
/// `MPO_UNUSED_BITS`: the bits that are neither an option nor a port type.
const MPO_UNUSED_BITS: u32 = !(0x23ff | 0x1_dc00);

/// `mach_port_options_t`.
#[repr(C)]
pub struct PortOptions {
    flags: u32,
    /// `mach_port_limits_t`: the queue limit `MPO_QLIMIT` sets.
    queue_limit: u32,
    reserved: [u64; 2],
}

/// `kern_return_t mach_port_construct(ipc_space_t, mach_port_options_ptr_t,
/// mach_port_context_t, mach_port_name_t *)`
///
/// FIXME (ACCURACY): the queue limit, the guard in `_context` and the kinds of
/// port the options name are not kept, so nothing enforces them.
///
/// # Safety
///
/// `options` is a readable `mach_port_options_t`, and `out` a writable
/// `mach_port_name_t`.
pub unsafe extern "C" fn mach_port_construct(
    task: Name,
    options: *const PortOptions,
    _context: u64,
    out: *mut Name,
) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    if options.is_null() || out.is_null() {
        return KERN_INVALID_ADDRESS;
    }
    // SAFETY: the caller's options.
    let flags = unsafe { (&raw const (*options).flags).read() };
    if flags & MPO_UNUSED_BITS != 0 {
        return KERN_INVALID_ARGUMENT;
    }
    let Ok(port) = Receiver::bind() else {
        return KERN_RESOURCE_SHORTAGE;
    };
    let name = insert(Right::Receive {
        port: Arc::new(port),
        send_refs: u32::from(flags & MPO_INSERT_SEND_RIGHT != 0),
    });
    // SAFETY: the caller's `mach_port_name_t`.
    unsafe { out.write(name) };
    KERN_SUCCESS
}

/// `kern_return_t mach_port_destruct(ipc_space_t, mach_port_name_t,
/// mach_port_delta_t srdelta, mach_port_context_t guard)`: give up the receive
/// right, and `srdelta` references to the send right beside it.
///
/// FIXME (ACCURACY): the guard is not checked, as none is kept.
pub extern "C" fn mach_port_destruct(task: Name, name: Name, delta: i32, _guard: u64) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    with(|space| {
        let send_refs = match space.names.get(&name) {
            Some(Right::Receive { send_refs, .. }) => *send_refs,
            Some(_) => return KERN_INVALID_RIGHT,
            None => return KERN_INVALID_NAME,
        };
        let left = i64::from(send_refs) + i64::from(delta);
        if delta > 0 || left < 0 {
            return KERN_INVALID_VALUE;
        }
        match left {
            0 => space.names.remove(&name),
            _ => space.names.insert(name, Right::Dead { refs: left as u32 }),
        };
        KERN_SUCCESS
    })
}

/// `kern_return_t mach_port_peek(ipc_space_t, mach_port_name_t,
/// mach_msg_trailer_type_t, mach_port_seqno_t *, mach_msg_size_t *,
/// mach_msg_id_t *, mach_msg_trailer_info_t, mach_msg_type_number_t *)`
///
/// `KERN_FAILURE` when no message is waiting. Ports keep no sequence numbers,
/// so only the next message can be asked about.
///
/// FIXME (ACCURACY): the trailer is reported empty, without its sender.
///
/// # Safety
///
/// The out-parameters are writable, and the trailer for `*trailer_count` bytes.
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn mach_port_peek(
    task: Name,
    name: Name,
    _trailer_type: u32,
    seqno: *mut u32,
    size: *mut u32,
    id: *mut i32,
    _trailer: *mut std::ffi::c_char,
    trailer_count: *mut u32,
) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    let Some(port) = receiver(name) else {
        return match with_right(name, |_| ()) {
            Some(()) => KERN_INVALID_RIGHT,
            None => KERN_INVALID_NAME,
        };
    };
    // SAFETY: the caller's sequence number, when it gives one.
    if !seqno.is_null() && unsafe { *seqno } != 0 {
        return KERN_FAILURE;
    }
    let Some((waiting, message_id)) = super::msg::waiting(&port) else {
        return KERN_FAILURE;
    };
    // SAFETY: the caller's out-parameters, written when not null.
    unsafe {
        if !size.is_null() {
            size.write(waiting);
        }
        if !id.is_null() {
            id.write(message_id);
        }
        if !trailer_count.is_null() {
            trailer_count.write(0);
        }
    }
    KERN_SUCCESS
}

/// `kern_return_t mach_port_deallocate(ipc_space_t, mach_port_name_t)`
pub extern "C" fn mach_port_deallocate(task: Name, name: Name) -> i32 {
    match other_task(task) {
        Err(code) => return code,
        Ok(Some((pid, image))) => {
            let op = super::control::Op::Deallocate { name };
            return super::control::request(task, pid, image, op).map_or_else(|c| c, |a| a.result);
        }
        Ok(None) => {}
    }
    if name == MACH_PORT_NULL || name == MACH_PORT_DEAD {
        return KERN_SUCCESS;
    }
    with(|space| release(space, name))
}

/// `kern_return_t mach_port_destroy(ipc_space_t, mach_port_name_t)`
pub extern "C" fn mach_port_destroy(task: Name, name: Name) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    destroy(name)
}

/// `kern_return_t mach_port_mod_refs(ipc_space_t, mach_port_name_t,
/// mach_port_right_t, mach_port_delta_t)`
pub extern "C" fn mach_port_mod_refs(task: Name, name: Name, right: u32, delta: i32) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    with(|space| {
        let Some(held) = space.names.get_mut(&name) else {
            return KERN_INVALID_NAME;
        };
        if held.type_bits() & type_of(right) == 0 {
            return KERN_INVALID_RIGHT;
        }
        match held {
            Right::Receive { send_refs, .. } if right == RIGHT_SEND => {
                let updated = *send_refs as i64 + delta as i64;
                if updated < 0 {
                    return KERN_INVALID_VALUE;
                }
                if updated > u32::MAX as i64 {
                    return KERN_UREFS_OVERFLOW;
                }
                *send_refs = updated as u32;
                KERN_SUCCESS
            }
            // Destroying the receive right leaves its send rights dead.
            Right::Receive { send_refs, .. } if delta == -1 && *send_refs > 0 => {
                let refs = *send_refs;
                space.names.insert(name, Right::Dead { refs });
                KERN_SUCCESS
            }
            Right::Send { refs, .. }
            | Right::Dead { refs }
            | Right::Task { refs, .. }
            | Right::Thread { refs, .. }
            | Right::Memory { refs, .. }
            | Right::File { refs, .. } => {
                let updated = *refs as i64 + delta as i64;
                if updated < 0 {
                    return KERN_INVALID_VALUE;
                }
                if updated > u32::MAX as i64 {
                    return KERN_UREFS_OVERFLOW;
                }
                *refs = updated as u32;
                if updated == 0 {
                    space.names.remove(&name);
                }
                KERN_SUCCESS
            }
            // A receive right and a port set have exactly one reference, so the
            // only legal delta is the one that destroys them.
            _ => match delta {
                0 => KERN_SUCCESS,
                -1 => {
                    space.names.remove(&name);
                    KERN_SUCCESS
                }
                _ => KERN_INVALID_VALUE,
            },
        }
    })
}

/// `kern_return_t mach_port_get_refs(ipc_space_t, mach_port_name_t,
/// mach_port_right_t, mach_port_urefs_t *)`
///
/// # Safety
///
/// `out` is a writable `mach_port_urefs_t`.
pub unsafe extern "C" fn mach_port_get_refs(
    task: Name,
    name: Name,
    right: u32,
    out: *mut u32,
) -> i32 {
    if out.is_null() {
        return KERN_INVALID_ADDRESS;
    }
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    let guard = read();
    let Some(held) = guard.names.get(&name) else {
        return KERN_INVALID_NAME;
    };
    let refs = match (held, held.type_bits() & type_of(right) != 0) {
        (_, false) => 0,
        (
            Right::Send { refs, .. }
            | Right::Dead { refs }
            | Right::Memory { refs, .. }
            | Right::File { refs, .. },
            true,
        ) => *refs,
        (Right::Receive { send_refs, .. }, true) if right == RIGHT_SEND => *send_refs,
        (_, true) => 1,
    };
    // SAFETY: the caller's `mach_port_urefs_t`.
    unsafe { out.write(refs) };
    KERN_SUCCESS
}

/// `kern_return_t mach_port_insert_right(ipc_space_t, mach_port_name_t,
/// mach_port_poly_t, mach_msg_type_name_t)`
///
/// The name is the caller's choice, not this space's, which is the one place a
/// caller writes into the namespace rather than reading a name out of it.
pub extern "C" fn mach_port_insert_right(
    task: Name,
    name: Name,
    right: Name,
    disposition: u32,
) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    let Some(address) = address_of(right) else {
        return KERN_INVALID_CAPABILITY;
    };
    let send = matches!(
        disposition,
        super::msg::MAKE_SEND | super::msg::COPY_SEND | super::msg::MOVE_SEND
    );
    with(|space| {
        if name == right {
            // Mach keeps send and receive rights to one port under one name, so
            // a send right inserted at the receive right's own name joins it.
            match space.names.get_mut(&name) {
                Some(Right::Receive { send_refs, .. }) if send => {
                    // A move onto its own name gives up the reference it adds.
                    if disposition != super::msg::MOVE_SEND {
                        *send_refs += 1;
                    }
                    return KERN_SUCCESS;
                }
                Some(Right::Send { refs, .. }) if send => {
                    // A move onto its own name gives up the reference it adds.
                    if disposition != super::msg::MOVE_SEND {
                        *refs += 1;
                    }
                    return KERN_SUCCESS;
                }
                _ => {}
            }
        }
        if space.names.contains_key(&name) {
            return KERN_RIGHT_EXISTS;
        }
        let inserted = match disposition {
            super::msg::MAKE_SEND | super::msg::COPY_SEND | super::msg::MOVE_SEND => Right::Send {
                address,
                refs: 1,
                claim: super::wire::claim(address),
                death: None,
            },
            super::msg::MAKE_SEND_ONCE | super::msg::MOVE_SEND_ONCE => Right::SendOnce { address },
            _ => return KERN_INVALID_VALUE,
        };
        space.names.insert(name, inserted);
        KERN_SUCCESS
    })
}

/// `kern_return_t mach_port_extract_right(ipc_space_t, mach_port_name_t,
/// mach_msg_type_name_t, mach_port_poly_t *, mach_msg_type_name_t *)`
///
/// The call a crash reporter makes to keep a send right to the port whose
/// receive right it is about to hand its handler.
///
/// # Safety
///
/// `out` and `out_type` are writable 32-bit words, or null.
pub unsafe extern "C" fn mach_port_extract_right(
    task: Name,
    name: Name,
    disposition: u32,
    out: *mut Name,
    out_type: *mut u32,
) -> i32 {
    match other_task(task) {
        Err(code) => return code,
        Ok(Some((pid, image))) => {
            let op = super::control::Op::Extract { name, disposition };
            let answer = match super::control::request(task, pid, image, op) {
                Ok(answer) => answer,
                Err(code) => return code,
            };
            let Some((extracted, kind)) = answer.right else {
                return match answer.result {
                    KERN_SUCCESS => KERN_FAILURE,
                    error => error,
                };
            };
            // SAFETY: the caller's out-parameters, written when not null.
            unsafe {
                if !out.is_null() {
                    out.write(extracted);
                }
                if !out_type.is_null() {
                    out_type.write(kind);
                }
            }
            return KERN_SUCCESS;
        }
        Ok(None) => {}
    }
    let Some(address) = address_of(name) else {
        return KERN_INVALID_NAME;
    };
    let (extracted, kind) = match disposition {
        super::msg::MAKE_SEND | super::msg::COPY_SEND => {
            (insert_send(address), super::msg::MOVE_SEND)
        }
        super::msg::MAKE_SEND_ONCE => (insert_send_once(address), super::msg::MOVE_SEND_ONCE),
        super::msg::MOVE_SEND => (name, super::msg::MOVE_SEND),
        _ => return KERN_INVALID_VALUE,
    };
    if !out.is_null() {
        // SAFETY: the caller's `mach_port_t`.
        unsafe { out.write(extracted) };
    }
    if !out_type.is_null() {
        // SAFETY: the caller's `mach_msg_type_name_t`.
        unsafe { out_type.write(kind) };
    }
    KERN_SUCCESS
}

/// `kern_return_t mach_port_type(ipc_space_t, mach_port_name_t, mach_port_type_t *)`
///
/// # Safety
///
/// `out` is a writable `mach_port_type_t`.
pub unsafe extern "C" fn mach_port_type(task: Name, name: Name, out: *mut u32) -> i32 {
    if out.is_null() {
        return KERN_INVALID_ADDRESS;
    }
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    let guard = read();
    let Some(held) = guard.names.get(&name) else {
        return KERN_INVALID_NAME;
    };
    // SAFETY: the caller's `mach_port_type_t`.
    unsafe { out.write(held.type_bits()) };
    KERN_SUCCESS
}

/// `kern_return_t mach_port_insert_member(ipc_space_t, mach_port_name_t,
/// mach_port_name_t pset)`
pub extern "C" fn mach_port_insert_member(task: Name, name: Name, pset: Name) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    if receiver(name).is_none() {
        return KERN_INVALID_RIGHT;
    }
    with(|space| match space.names.get_mut(&pset) {
        Some(Right::Set(members)) => {
            if !members.contains(&name) {
                members.push(name);
            }
            KERN_SUCCESS
        }
        Some(_) => KERN_INVALID_RIGHT,
        None => KERN_INVALID_NAME,
    })
}

/// `kern_return_t mach_port_move_member(ipc_space_t, mach_port_name_t,
/// mach_port_name_t after)`
///
/// A member belongs to at most one set, so this is a removal from every set
/// followed by an insertion - and `MACH_PORT_NULL` for `after` is the removal
/// on its own.
pub extern "C" fn mach_port_move_member(task: Name, name: Name, after: Name) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    if receiver(name).is_none() {
        return KERN_INVALID_RIGHT;
    }
    with(|space| {
        for right in space.names.values_mut() {
            if let Right::Set(members) = right {
                members.retain(|member| *member != name);
            }
        }
        if after == MACH_PORT_NULL {
            return KERN_SUCCESS;
        }
        match space.names.get_mut(&after) {
            Some(Right::Set(members)) => {
                members.push(name);
                KERN_SUCCESS
            }
            Some(_) => KERN_INVALID_RIGHT,
            None => KERN_INVALID_NAME,
        }
    })
}

/// `kern_return_t mach_port_get_set_status(...)` and the attribute calls beside
/// it, which set queue limits and other things this transport does not model.
///
/// Accepted rather than refused: every one of them is advisory - a caller that
/// is told its queue limit was raised behaves the same either way - and the
/// alternative is failing an initialisation that had nothing wrong with it.
pub extern "C" fn mach_port_set_attributes(
    task: Name,
    name: Name,
    flavor: i32,
    info: *mut std::ffi::c_void,
    count: u32,
) -> i32 {
    match other_task(task) {
        Err(code) => return code,
        Ok(Some((pid, image))) => {
            let mut words = [0u32; super::control::MAX_INFO];
            let count = (count as usize).min(words.len());
            if !info.is_null() {
                // SAFETY: the caller's `count` words of `mach_port_info_t`.
                let given = unsafe { std::slice::from_raw_parts(info.cast::<u32>(), count) };
                words[..count].copy_from_slice(given);
            }
            let op = super::control::Op::SetAttributes {
                name,
                flavor,
                info: words,
                count: count as u32,
            };
            return super::control::request(task, pid, image, op).map_or_else(|c| c, |a| a.result);
        }
        Ok(None) => {}
    }
    let guard = read();
    match guard.names.contains_key(&name) {
        true => KERN_SUCCESS,
        false => KERN_INVALID_NAME,
    }
}

/// `MACH_NOTIFY_NO_SENDERS`, from `<mach/notify.h>`: `MACH_NOTIFY_FIRST + 6`.
pub const NOTIFY_NO_SENDERS: i32 = 0o106;
/// `MACH_NOTIFY_PORT_DELETED`: a name with a dead-name request was given up.
pub const NOTIFY_PORT_DELETED: i32 = 0o101;
/// `MACH_NOTIFY_DEAD_NAME`: the port behind a name was destroyed.
pub const NOTIFY_DEAD_NAME: i32 = 0o110;

/// `kern_return_t mach_port_request_notification(ipc_space_t, mach_port_name_t,
/// mach_msg_id_t, mach_port_mscount_t, mach_port_name_t notify,
/// mach_msg_type_name_t, mach_port_name_t *previous)`
///
/// `MACH_NOTIFY_NO_SENDERS` on a receive right and `MACH_NOTIFY_DEAD_NAME` on a
/// send right are delivered - see [`super::senders`] - because they are how a
/// process learns that the one at the other end has exited.
///
/// FIXME (ACCURACY): any other request is accepted and never delivered.
///
/// # Safety
///
/// `previous` is a writable `mach_port_name_t`, or null.
pub unsafe extern "C" fn mach_port_request_notification(
    task: Name,
    name: Name,
    id: i32,
    sync: u32,
    notify: Name,
    disposition: u32,
    previous: *mut Name,
) -> i32 {
    if task != TASK_SELF {
        return KERN_INVALID_TASK;
    }
    let held = with_right(name, |right| matches!(right, Right::Receive { .. }));
    let Some(is_receive) = held else {
        return KERN_INVALID_NAME;
    };
    if id == NOTIFY_NO_SENDERS && !is_receive {
        return KERN_INVALID_RIGHT;
    }
    let port = receiver(name);
    // Where the notification goes. A `MAKE_` disposition names the receive right
    // it is made from and leaves it alone; a `MOVE_` one hands over a send-once
    // right, which the request consumes whether or not it ever fires.
    let destination = (notify != MACH_PORT_NULL)
        .then(|| address_of(notify))
        .flatten();
    if notify != MACH_PORT_NULL
        && matches!(
            disposition,
            super::msg::MOVE_SEND_ONCE | super::msg::MOVE_SEND
        )
    {
        with(|space| release(space, notify));
    }
    if !previous.is_null() {
        // SAFETY: the caller's `mach_port_name_t`.
        unsafe { previous.write(MACH_PORT_NULL) };
    }
    if id == NOTIFY_DEAD_NAME
        && let Some(result) = request_dead_name(name, destination, sync, previous)
    {
        return result;
    }
    if id == NOTIFY_NO_SENDERS
        && let Some(port) = port
        && super::senders::request(port.address(), destination, sync)
    {
        return KERN_SUCCESS;
    }
    announce_undelivered_notifications(id);
    KERN_SUCCESS
}

/// The dead-name half of [`mach_port_request_notification`]; `None` for a right
/// whose port cannot be watched.
fn request_dead_name(
    name: Name,
    notify: Option<Address>,
    sync: u32,
    previous: *mut Name,
) -> Option<i32> {
    use libc::os::fd::AsRawFd;
    let mut replaced = None;
    let answer = with(|space| match space.names.get_mut(&name)? {
        // Already dead: `sync` asks for the news at once.
        Right::Dead { refs } => match notify {
            Some(notify) if sync != 0 => {
                *refs = refs.saturating_add(1);
                Some((KERN_SUCCESS, Some(notify)))
            }
            Some(_) => Some((KERN_INVALID_ARGUMENT, None)),
            None => Some((KERN_SUCCESS, None)),
        },
        Right::Send {
            address,
            claim: Some(claim),
            death,
            ..
        } => {
            replaced = death.take().map(|death| death.withdraw());
            if let Some(notify) = notify {
                let watched =
                    super::senders::watch_death(name, *address, claim.as_raw_fd(), notify);
                *death = Some(watched?);
            }
            Some((KERN_SUCCESS, None))
        }
        _ => None,
    });
    let (result, tell) = answer?;
    if let Some(notify) = tell {
        super::msg::deliver_notification(notify, NOTIFY_DEAD_NAME, name);
    }
    if let Some(address) = replaced
        && !previous.is_null()
    {
        // SAFETY: the caller's `mach_port_name_t`.
        unsafe { previous.write(insert_send_once(address)) };
    }
    Some(result)
}

fn announce_undelivered_notifications(id: i32) {
    static SAID: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !said.contains(&id) {
        said.push(id);
        eprintln!(
            "rosemary: mach_port_request_notification {id:#o} accepted but never delivered - \
             nothing here watches this kind of port event, so a caller waiting for it waits \
             forever rather than being told a live port died"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A receive right with a send right made at its own name, as Firefox's
    /// crash helper builds each end of a channel.
    fn receive_with_send() -> Name {
        let mut name = MACH_PORT_NULL;
        // SAFETY: a live local for the out-parameter.
        unsafe { mach_port_allocate(TASK_SELF, RIGHT_RECEIVE, &mut name) };
        assert_eq!(
            mach_port_insert_right(TASK_SELF, name, name, super::super::msg::MAKE_SEND),
            KERN_SUCCESS
        );
        name
    }

    fn refs(name: Name, right: u32) -> u32 {
        let mut refs = 0;
        // SAFETY: a live local for the out-parameter.
        assert_eq!(
            unsafe { mach_port_get_refs(TASK_SELF, name, right, &mut refs) },
            KERN_SUCCESS
        );
        refs
    }

    /// How Chromium makes the port behind each of its events.
    #[test]
    fn a_constructed_port_has_the_send_right_it_was_asked_for() {
        let options = PortOptions {
            flags: MPO_INSERT_SEND_RIGHT,
            queue_limit: 0,
            reserved: [0; 2],
        };
        let mut name = MACH_PORT_NULL;
        // SAFETY: live locals.
        let made = unsafe { mach_port_construct(TASK_SELF, &options, 0, &mut name) };
        assert_eq!(made, KERN_SUCCESS);
        assert!(receiver(name).is_some());
        assert_eq!(refs(name, RIGHT_SEND), 1);
        assert_eq!(mach_port_destruct(TASK_SELF, name, -1, 0), KERN_SUCCESS);
        assert_eq!(mach_port_destruct(TASK_SELF, name, 0, 0), KERN_INVALID_NAME);
    }

    #[test]
    fn deallocating_a_receive_rights_name_drops_its_send_right_first() {
        let name = receive_with_send();
        let mut kind = 0;
        // SAFETY: a live local for the out-parameter.
        unsafe { mach_port_type(TASK_SELF, name, &mut kind) };
        assert_eq!(kind, type_of(RIGHT_RECEIVE) | type_of(RIGHT_SEND));
        assert_eq!(refs(name, RIGHT_SEND), 1);

        assert_eq!(mach_port_deallocate(TASK_SELF, name), KERN_SUCCESS);
        assert_eq!(refs(name, RIGHT_SEND), 0);
        assert!(receiver(name).is_some(), "the receive right stays");
        assert_eq!(mach_port_deallocate(TASK_SELF, name), KERN_INVALID_RIGHT);
        destroy(name);
    }

    #[test]
    fn destroying_a_receive_right_leaves_its_send_rights_dead() {
        let name = receive_with_send();
        assert_eq!(
            mach_port_mod_refs(TASK_SELF, name, RIGHT_SEND, 1),
            KERN_SUCCESS
        );
        assert_eq!(
            mach_port_mod_refs(TASK_SELF, name, RIGHT_RECEIVE, -1),
            KERN_SUCCESS
        );
        assert!(receiver(name).is_none());
        assert_eq!(refs(name, RIGHT_DEAD_NAME), 2);
        destroy(name);
    }

    /// The mistake this constant exists to stop: `MACH_PORT_RIGHT_SEND` is
    /// zero and `MACH_PORT_RIGHT_RECEIVE` is one, so a table indexed the
    /// intuitive way round hands out a send right to a caller that asked to
    /// receive.
    #[test]
    fn the_right_numbers_are_the_headers_and_not_the_intuitive_order() {
        assert_eq!(RIGHT_SEND, 0);
        assert_eq!(RIGHT_RECEIVE, 1);
        assert_eq!(type_of(RIGHT_SEND), 0x0001_0000);
        assert_eq!(type_of(RIGHT_RECEIVE), 0x0002_0000);
        assert_eq!(type_of(RIGHT_DEAD_NAME), 0x0010_0000);
    }

    #[test]
    fn allocating_a_receive_right_gives_a_name_that_reports_itself_as_one() {
        let mut name = MACH_PORT_NULL;
        // SAFETY: a live local for the out-parameter.
        assert_eq!(
            unsafe { mach_port_allocate(TASK_SELF, RIGHT_RECEIVE, &mut name) },
            KERN_SUCCESS
        );
        assert_ne!(name, MACH_PORT_NULL);

        let mut bits = 0;
        assert_eq!(
            unsafe { mach_port_type(TASK_SELF, name, &mut bits) },
            KERN_SUCCESS
        );
        assert_eq!(bits, type_of(RIGHT_RECEIVE));

        // A receive right cannot be deallocated, only destroyed - the check
        // that catches "deallocate the port you are about to listen on".
        assert_eq!(mach_port_deallocate(TASK_SELF, name), KERN_INVALID_RIGHT);
        assert_eq!(mach_port_destroy(TASK_SELF, name), KERN_SUCCESS);
        assert_eq!(mach_port_destroy(TASK_SELF, name), KERN_INVALID_NAME);
    }

    /// CoreCLR's exception port: a send right made at the receive right's own
    /// name, after which the name must still be receivable.
    #[test]
    fn a_send_right_inserted_at_its_receive_name_keeps_the_receive_right() {
        let mut name = MACH_PORT_NULL;
        // SAFETY: a live local for the out-parameter.
        unsafe { mach_port_allocate(TASK_SELF, RIGHT_RECEIVE, &mut name) };
        assert_eq!(
            mach_port_insert_right(TASK_SELF, name, name, super::super::msg::MAKE_SEND),
            KERN_SUCCESS
        );
        assert!(receiver(name).is_some());
        assert_eq!(mach_port_destroy(TASK_SELF, name), KERN_SUCCESS);
    }

    /// Crashpad's sequence: allocate a receive right, extract a send right to
    /// keep, hand the receive right away.
    #[test]
    fn a_send_right_extracted_from_a_receive_right_names_the_same_port() {
        let mut receive = MACH_PORT_NULL;
        // SAFETY: a live local for the out-parameter.
        unsafe { mach_port_allocate(TASK_SELF, RIGHT_RECEIVE, &mut receive) };

        let (mut send, mut kind) = (MACH_PORT_NULL, 0);
        // SAFETY: two live locals for the out-parameters.
        let rc = unsafe {
            mach_port_extract_right(
                TASK_SELF,
                receive,
                super::super::msg::MAKE_SEND,
                &mut send,
                &mut kind,
            )
        };
        assert_eq!(rc, KERN_SUCCESS);
        assert_eq!(kind, super::super::msg::MOVE_SEND);
        assert_ne!(send, receive);
        assert_eq!(address_of(send), address_of(receive));
        assert_eq!(destination(send).unwrap().1, false, "not send-once");

        mach_port_destroy(TASK_SELF, receive);
        mach_port_deallocate(TASK_SELF, send);
    }

    #[test]
    fn a_send_right_is_reference_counted_and_the_name_survives_until_the_last_one() {
        let mut receive = MACH_PORT_NULL;
        // SAFETY: a live local for the out-parameter.
        unsafe { mach_port_allocate(TASK_SELF, RIGHT_RECEIVE, &mut receive) };
        let address = address_of(receive).unwrap();

        let first = insert_send(address);
        let second = insert_send(address);
        assert_eq!(first, second, "the same port keeps the same name");

        assert_eq!(mach_port_deallocate(TASK_SELF, first), KERN_SUCCESS);
        assert!(address_of(first).is_some(), "one reference is still held");
        assert_eq!(mach_port_deallocate(TASK_SELF, first), KERN_SUCCESS);
        assert!(address_of(first).is_none());
        mach_port_destroy(TASK_SELF, receive);
    }

    #[test]
    fn a_port_set_holds_the_members_put_into_it() {
        let mut set = MACH_PORT_NULL;
        let mut member = MACH_PORT_NULL;
        // SAFETY: live locals for the out-parameters.
        unsafe {
            mach_port_allocate(TASK_SELF, RIGHT_PORT_SET, &mut set);
            mach_port_allocate(TASK_SELF, RIGHT_RECEIVE, &mut member);
        }
        assert_eq!(
            mach_port_insert_member(TASK_SELF, member, set),
            KERN_SUCCESS
        );
        assert_eq!(members(set).unwrap(), vec![member]);
        // A set is not a receive right, and inserting one into itself is not a
        // question with an answer.
        assert_eq!(
            mach_port_insert_member(TASK_SELF, set, set),
            KERN_INVALID_RIGHT
        );
        assert_eq!(
            mach_port_move_member(TASK_SELF, member, MACH_PORT_NULL),
            KERN_SUCCESS
        );
        assert!(members(set).unwrap().is_empty());

        mach_port_destroy(TASK_SELF, set);
        mach_port_destroy(TASK_SELF, member);
    }

    /// A receive right somebody else still holds cannot be moved out from under
    /// them - the check that stops this process reading a socket another
    /// process now owns.
    #[test]
    fn a_receive_right_in_use_is_not_moved() {
        let mut name = MACH_PORT_NULL;
        // SAFETY: a live local for the out-parameter.
        unsafe { mach_port_allocate(TASK_SELF, RIGHT_RECEIVE, &mut name) };
        let held = receiver(name).expect("a receive right");
        assert_eq!(move_receive(name).err(), Some(MACH_SEND_INVALID_RIGHT));
        assert!(receiver(name).is_some(), "the right was put back");
        drop(held);
        assert!(move_receive(name).is_ok());
    }
}
