//! The ports a stub has in the place of its guest's and of the services'.
//!
//! The kernel lets a right that answers a message be used only by the task that
//! received the message, and a service may insist that the sender of a message made
//! the right to answer it. So whatever a service is to send the guest comes to a port
//! of the stub's, which passes it on, and so does the guest's answer to it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::*;
use crate::mach_msg::mach_msg_destroy;

const MACH_PORT_RIGHT_SEND: u32 = 0;
const MACH_MSG_TYPE_MOVE_RECEIVE: u8 = 16;
const MACH_PORT_RIGHT_PORT_SET: u32 = 3;
const MACH_NOTIFY_NO_SENDERS: u32 = 0o106;
const MACH_NOTIFY_DEAD_NAME: u32 = 0o110;
/// `sizeof(mach_port_options_t)`, whose first word is its flags.
const PORT_OPTIONS_SIZE: usize = 24;
/// The kind of port that some receivers insist on being told to answer at.
const MPO_REPLY_PORT: u32 = 0x1000;
/// The pid in an audit token. The kernel's is 0.
const AUDIT_TOKEN_PID: usize = 5;

unsafe extern "C" {
    fn mach_port_construct(task: u32, options: *mut u8, context: u64, name: *mut u32) -> i32;
    fn mach_port_insert_member(task: u32, name: u32, set: u32) -> i32;
    fn mach_port_extract_member(task: u32, name: u32, set: u32) -> i32;
    fn mach_port_kobject(task: u32, name: u32, ty: *mut u32, address: *mut u64) -> i32;
    fn mach_port_get_attributes(
        task: u32,
        name: u32,
        flavor: i32,
        info: *mut u32,
        count: *mut u32,
    ) -> i32;
    fn mach_port_request_notification(
        task: u32,
        name: u32,
        id: i32,
        sync: u32,
        notify: u32,
        disposition: u32,
        previous: *mut u32,
    ) -> i32;
}

/// What a port that gets one message at a time is for.
#[derive(Debug, Clone, Copy, PartialEq)]
enum OneShot {
    /// A service's answer to the guest.
    Reply,
    /// The guest's answer to a service.
    Answer,
}

#[derive(Debug, Clone, Copy)]
enum Target {
    /// The right to pass the one message on to, unless that is called off.
    Once(OneShot, Option<u32>),
    /// The port that all messages are for, and whose it is.
    All(u32, Owner),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Owner {
    Guest,
    Service,
}

#[derive(Default)]
struct State {
    targets: HashMap<u32, Target>,
    /// The stub's port for each port that it stands in for.
    stand_ins: HashMap<u32, u32>,
    /// Ports for one message each.
    idle: Vec<u32>,
}

pub(super) struct Ports {
    /// The set every one of them is in, unless what it got last is still being sent.
    set: u32,
    state: Mutex<State>,
}

impl Ports {
    /// Start passing messages on.
    pub(super) fn start() -> Result<Arc<Self>, u32> {
        let mut set = MACH_PORT_NULL;
        // SAFETY: a valid out-pointer.
        let kr = unsafe { mach_port_allocate(this_task(), MACH_PORT_RIGHT_PORT_SET, &mut set) };
        if kr != 0 {
            return Err(kr as u32);
        }
        let ports = Arc::new(Ports {
            set,
            state: Mutex::default(),
        });
        let served = ports.clone();
        start_thread(move || {
            while let Some(received) = receive(served.set, &|| false) {
                served.pass_on(received);
            }
        });
        Ok(ports)
    }

    /// Put the stub's ports in the place of those in `message` that it is to pass
    /// messages on from. Returns the one for the reply.
    pub(super) fn stand_in(&self, message: &mut Message) -> Option<u32> {
        for at in message.guest_ports() {
            let guest = u32_at(&message.data, at);
            if let Some(own) = self.stand_in_for(guest, Owner::Guest) {
                message.data[at..at + 4].copy_from_slice(&own.to_le_bytes());
            }
        }
        let state = self.state.lock().unwrap();
        let to = message.ports[DESTINATION];
        if let Some(&Target::All(service, Owner::Service)) = state.targets.get(&to) {
            let own = message.set_port(DESTINATION, service, MACH_MSG_TYPE_COPY_SEND);
            // SAFETY: the right that came with the message.
            unsafe { mach_port_deallocate(this_task(), own) };
        }
        drop(state);
        self.answered_at(message, OneShot::Reply)
    }

    /// Undo [`Self::stand_in`] for a message not sent. `returned` if the right to
    /// `reply` was made and is in the message.
    pub(super) fn withdraw(&self, reply: Option<u32>, message: &mut Message, returned: bool) {
        if let Some(reply) = reply {
            self.call_off(reply, message, returned);
        }
        let state = self.state.lock().unwrap();
        if let Some(&own) = state.stand_ins.get(&message.ports[DESTINATION]) {
            // SAFETY: the stub's port, for the guest to have its right to again.
            unsafe { make_send(own) };
            let service = message.set_port(DESTINATION, own, MACH_MSG_TYPE_MOVE_SEND);
            if returned {
                // SAFETY: the right the kernel made of the copy it was sent with.
                unsafe { mach_port_deallocate(this_task(), service) };
            }
        }
        for at in message.guest_ports() {
            let own = u32_at(&message.data, at);
            let Some(&Target::All(guest, Owner::Guest)) = state.targets.get(&own) else {
                continue;
            };
            message.data[at..at + 4].copy_from_slice(&guest.to_le_bytes());
            // SAFETY: the message's right becomes one to the guest's port.
            unsafe {
                mach_port_mod_refs(this_task(), guest, MACH_PORT_RIGHT_SEND, 1);
                mach_port_deallocate(this_task(), own);
            }
        }
    }

    /// A send right to the stub's port for `port`, in exchange for one to that. `None`
    /// if there is none to be had.
    fn stand_in_for(&self, port: u32, owner: Owner) -> Option<u32> {
        let mut state = self.state.lock().unwrap();
        if let Some(&own) = state.stand_ins.get(&port) {
            // SAFETY: the right to `port` is one more than the stub needs.
            unsafe {
                mach_port_deallocate(this_task(), port);
                make_send(own);
            }
            return Some(own);
        }
        let mut own = MACH_PORT_NULL;
        // SAFETY: a valid out-pointer, and this task's port and set.
        unsafe {
            if mach_port_allocate(this_task(), MACH_PORT_RIGHT_RECEIVE, &mut own) != 0 {
                return None;
            }
            make_send(own);
        }
        if !self.pass_all_on(&mut state, own, port, owner) {
            // It is dead already.
            destroy(own);
            return None;
        }
        Some(own)
    }

    /// Pass everything sent to the stub's port `own` on to `port`, as long as both are in
    /// use. Returns whether `port` is.
    fn pass_all_on(&self, state: &mut State, own: u32, port: u32, owner: Owner) -> bool {
        if !request_notification(port, MACH_NOTIFY_DEAD_NAME, 0, own) {
            return false;
        }
        request_notification(own, MACH_NOTIFY_NO_SENDERS, 0, own);
        state.targets.insert(own, Target::All(port, owner));
        state.stand_ins.insert(port, own);
        // SAFETY: this task's port and set.
        unsafe { mach_port_insert_member(this_task(), own, self.set) };
        true
    }

    /// Keep the rights to connection ports in `message`, which is for the guest, and give
    /// it rights to ports of the stub's instead: those move once, which they have.
    ///
    /// The kernel does not say which ports are such. A connection has one for each end,
    /// so the send rights that come along with a receive right are taken to be.
    fn keep_connection(&self, message: &mut Message) {
        if message.bits & MACH_MSGH_BITS_COMPLEX == 0 {
            return;
        }
        let of = |message: &Message, disposition| -> Vec<usize> {
            let all = descriptors(&message.data).unwrap_or_default();
            all.into_iter()
                .filter(|&(_, ty)| ty == MACH_MSG_PORT_DESCRIPTOR)
                .map(|(at, _)| at)
                .filter(|&at| message.data[at + DESCRIPTOR_DISPOSITION] == disposition)
                .filter(|&at| !matches!(u32_at(&message.data, at), MACH_PORT_NULL | MACH_PORT_DEAD))
                .collect()
        };
        let received = of(message, MACH_MSG_TYPE_MOVE_RECEIVE);
        if received.is_empty() {
            return;
        }
        for at in of(message, MACH_MSG_TYPE_MOVE_SEND) {
            let service = u32_at(&message.data, at);
            if port_type(service) & MACH_PORT_TYPE_RECEIVE == 0
                && !is_kernel_object(service)
                && let Some(own) = self.stand_in_for(service, Owner::Service)
            {
                message.data[at..at + 4].copy_from_slice(&own.to_le_bytes());
            }
        }
        for at in received {
            let mut guest = MACH_PORT_NULL;
            // SAFETY: a valid out-pointer.
            let kr =
                unsafe { mach_port_allocate(this_task(), MACH_PORT_RIGHT_RECEIVE, &mut guest) };
            if kr != 0 {
                continue;
            }
            // SAFETY: the port just made.
            unsafe { make_send(guest) };
            let kept = u32_at(&message.data, at);
            let mut state = self.state.lock().unwrap();
            self.pass_all_on(&mut state, kept, guest, Owner::Guest);
            message.data[at..at + 4].copy_from_slice(&guest.to_le_bytes());
        }
    }

    /// Have `message` answered at a port of the stub's, if it is to be answered once.
    fn answered_at(&self, message: &mut Message, kind: OneShot) -> Option<u32> {
        if message.disposition(REPLY) != MACH_MSG_TYPE_MOVE_SEND_ONCE {
            return None;
        }
        let mut state = self.state.lock().unwrap();
        let own = state.idle.pop().or_else(|| one_shot_port(self.set))?;
        let right = message.set_port(REPLY, own, MACH_MSG_TYPE_MAKE_SEND_ONCE);
        state.targets.insert(own, Target::Once(kind, Some(right)));
        Some(own)
    }

    /// Undo [`Self::answered_at`].
    fn call_off(&self, own: u32, message: &mut Message, returned: bool) {
        let mut state = self.state.lock().unwrap();
        let Some(&Target::Once(kind, Some(right))) = state.targets.get(&own) else {
            return;
        };
        let made = message.set_port(REPLY, right, MACH_MSG_TYPE_MOVE_SEND_ONCE);
        if returned {
            state.targets.insert(own, Target::Once(kind, None));
            // The notification of this makes the port idle.
            // SAFETY: a right of this task that nothing else names.
            unsafe { mach_port_deallocate(this_task(), made) };
        } else {
            state.targets.remove(&own);
            state.idle.push(own);
        }
    }

    fn pass_on(self: &Arc<Self>, received: Received) {
        let own = u32_at(&received.message, MSGH_LOCAL);
        let mut state = self.state.lock().unwrap();
        match state.targets.get(&own).copied() {
            Some(Target::Once(kind, right)) => {
                // The only right there was to the port is used up.
                state.targets.remove(&own);
                state.idle.push(own);
                drop(state);
                if let Some(right) = right {
                    self.pass_answer_on(received, kind, right);
                }
            }
            Some(Target::All(port, owner)) => {
                let id = u32_at(&received.message, MSGH_ID);
                match id {
                    MACH_NOTIFY_NO_SENDERS if received.is_kernels() => {
                        without_senders(&mut state, own, port);
                    }
                    MACH_NOTIFY_DEAD_NAME if received.is_kernels() => {
                        // The notification came with a reference of its own.
                        // SAFETY: that reference.
                        unsafe { mach_port_deallocate(this_task(), port) };
                        forget(&mut state, own, port);
                    }
                    _ => {
                        drop(state);
                        self.pass_one_on(received, own, port, owner);
                    }
                }
            }
            None => {}
        }
    }

    /// Send `port` what was sent to `own`.
    fn pass_one_on(self: &Arc<Self>, received: Received, own: u32, port: u32, owner: Owner) {
        let header = u32_at(&received.message, 0);
        let answered_at = u32_at(&received.message, MSGH_REMOTE);
        let message = match owner {
            Owner::Guest => received.with_trailer(),
            Owner::Service => Message::received(received.message),
        };
        let Some(mut message) = message else {
            return;
        };
        if answered_at != MACH_PORT_NULL {
            let disposition = (header & PORT_BITS_MASK) as u8;
            message.set_port(REPLY, answered_at, disposition);
        }
        if owner == Owner::Guest {
            self.keep_connection(&mut message);
        }
        let answer = self.answered_at(&mut message, OneShot::Answer);
        message.set_port(DESTINATION, port, MACH_MSG_TYPE_COPY_SEND);
        message.options |= MACH_SEND_TIMEOUT;
        let kr = message.send();
        if !returns_message(kr) {
            self.settle(message, answer, kr);
            return;
        }
        // The queue is full. What comes next to this port has to wait, and
        // only that.
        // SAFETY: this task's port and set.
        unsafe { mach_port_extract_member(this_task(), own, self.set) };
        let ports = self.clone();
        start_thread(move || {
            message.options &= !MACH_SEND_TIMEOUT;
            let kr = message.send_uninterrupted();
            ports.settle(message, answer, kr);
            // SAFETY: as above. Only a message to the port can end it.
            unsafe { mach_port_insert_member(this_task(), own, ports.set) };
        });
    }

    /// Release what a message passed on still has if its send, with the result
    /// `kr`, failed.
    fn settle(&self, mut message: Message, answer: Option<u32>, kr: u32) {
        if kr == MACH_MSG_SUCCESS {
            return;
        }
        if let Some(answer) = answer {
            self.call_off(answer, &mut message, returns_message(kr));
        }
        if message.ports[REPLY] != MACH_PORT_NULL {
            // SAFETY: the right that came with the message. The service hears of it.
            unsafe { mach_port_deallocate(this_task(), message.ports[REPLY]) };
        }
        message.destroy();
    }

    /// Send an answer to `right`, which is used up in any case.
    fn pass_answer_on(&self, received: Received, kind: OneShot, right: u32) {
        // The kernel says so if there will be no answer. Without the right to it, the
        // kernel tells whoever waits for the answer the same.
        let message = match u32_at(&received.message, MSGH_ID) {
            MACH_NOTIFY_SEND_ONCE if received.is_kernels() => None,
            _ => match kind {
                OneShot::Reply => received.with_trailer(),
                // The service is to see the stub answer.
                OneShot::Answer => Message::received(received.message),
            },
        };
        let Some(mut message) = message else {
            // SAFETY: the right that came with the request.
            unsafe { mach_port_deallocate(this_task(), right) };
            return;
        };
        if kind == OneShot::Reply {
            self.keep_connection(&mut message);
        }
        message.set_port(DESTINATION, right, MACH_MSG_TYPE_MOVE_SEND_ONCE);
        if message.send_uninterrupted() != MACH_MSG_SUCCESS {
            message.destroy();
        }
    }
}

fn without_senders(state: &mut State, own: u32, port: u32) {
    // Rights to the port are made under the lock, so none comes to be meanwhile.
    match senders(own) {
        Some((made, true)) => {
            request_notification(own, MACH_NOTIFY_NO_SENDERS, made, own);
        }
        _ => forget(state, own, port),
    }
}

/// Give up the port `own` that stood in for `port`.
fn forget(state: &mut State, own: u32, port: u32) {
    state.targets.remove(&own);
    state.stand_ins.remove(&port);
    // SAFETY: the stub's right, used no more.
    unsafe { mach_port_deallocate(this_task(), port) };
    destroy(own);
}

fn is_kernel_object(port: u32) -> bool {
    const IKOT_NONE: u32 = 0;
    /// What the kernel says of a port that is none, for lack of a type to show.
    const UNKNOWN: u32 = !0;
    let (mut ty, mut address) = (IKOT_NONE, 0);
    // SAFETY: valid out-pointers.
    unsafe { mach_port_kobject(this_task(), port, &mut ty, &mut address) };
    !matches!(ty, IKOT_NONE | UNKNOWN)
}

fn destroy(port: u32) {
    // SAFETY: a port this task made and names no more. Other rights to it die.
    unsafe { mach_port_mod_refs(this_task(), port, MACH_PORT_RIGHT_RECEIVE, -1) };
}

fn one_shot_port(set: u32) -> Option<u32> {
    let mut port = MACH_PORT_NULL;
    let mut options = [0; PORT_OPTIONS_SIZE];
    options[..4].copy_from_slice(&MPO_REPLY_PORT.to_le_bytes());
    // SAFETY: valid pointers, and this task's port and set.
    let made = unsafe {
        mach_port_construct(this_task(), options.as_mut_ptr(), 0, &mut port) == 0
            && mach_port_insert_member(this_task(), port, set) == 0
    };
    made.then_some(port)
}

/// # Safety
/// `port` is a port of this task's.
unsafe fn make_send(port: u32) {
    let disposition = u32::from(MACH_MSG_TYPE_MAKE_SEND);
    // SAFETY: by the caller.
    unsafe { mach_port_insert_right(this_task(), port, port, disposition) };
}

fn request_notification(port: u32, id: u32, sync: u32, notify: u32) -> bool {
    let mut previous = MACH_PORT_NULL;
    // SAFETY: ports of this task, and a valid out-pointer.
    unsafe {
        mach_port_request_notification(
            this_task(),
            port,
            id as i32,
            sync,
            notify,
            u32::from(MACH_MSG_TYPE_MAKE_SEND_ONCE),
            &mut previous,
        ) == 0
    }
}

/// How many times a send right to `port` was made, and whether there is one now.
fn senders(port: u32) -> Option<(u32, bool)> {
    const MACH_PORT_RECEIVE_STATUS: i32 = 2;
    /// `mach_port_status_t`, with `mps_mscount` and `mps_srights`.
    const STATUS_WORDS: usize = 10;
    const MSCOUNT: usize = 2;
    const SRIGHTS: usize = 6;
    let mut status = [0; STATUS_WORDS];
    let mut count = STATUS_WORDS as u32;
    // SAFETY: valid out-pointers, the buffer as long as said.
    let kr = unsafe {
        mach_port_get_attributes(
            this_task(),
            port,
            MACH_PORT_RECEIVE_STATUS,
            status.as_mut_ptr(),
            &mut count,
        )
    };
    (kr == 0).then(|| (status[MSCOUNT], status[SRIGHTS] != 0))
}

impl Received {
    fn is_kernels(&self) -> bool {
        let pid = TRAILER_AUDIT_TOKEN + AUDIT_TOKEN_PID * size_of::<u32>();
        self.trailer.len() >= AUDIT_TRAILER_SIZE && u32_at(&self.trailer, pid) == 0
    }

    /// The message to send to the guest. It is to see who really sent it, so the
    /// trailer goes along, for [`restore_sender`] to put back.
    ///
    /// FIXME (ACCURACY): that takes the place of any auxiliary data it came with.
    fn with_trailer(self) -> Option<Message> {
        let mut message = Message::received(self.message)?;
        if let Some(trailer) = self.trailer.first_chunk() {
            message.aux = origin(trailer);
            message.options |= MACH64_MSG_VECTOR;
        }
        Some(message)
    }
}

impl Message {
    /// Where the descriptors for the guest's own ports have their names.
    fn guest_ports(&self) -> Vec<usize> {
        let all = descriptors(&self.data).unwrap_or_default();
        let at = |&i: &u32| all.get(i as usize).map(|&(at, _)| at);
        let guests = self.guest_ports.iter().filter_map(at);
        // One that has died on the way has another disposition, or none.
        guests
            .filter(|at| self.data[at + DESCRIPTOR_DISPOSITION] == MACH_MSG_TYPE_MOVE_SEND)
            .filter(|&at| !matches!(u32_at(&self.data, at), MACH_PORT_NULL | MACH_PORT_DEAD))
            .collect()
    }

    /// Release the rights and memory of a received message that was not sent on.
    fn destroy(mut self) {
        self.fill_header();
        // SAFETY: its rights and memory are this task's and used no more.
        unsafe { mach_msg_destroy(self.data.as_mut_ptr()) };
    }
}
