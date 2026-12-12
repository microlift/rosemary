//! Messages a guest child sends to host services, sent by its stub.
//!
//! A service tells who is asking from the message's audit trailer, which the
//! kernel fills in for the task that sent it. A guest child is its stub as far
//! as the host knows, so one sent by the companion names the wrong process:
//! launchservicesd, for one, then registers the companion as the application.
//!
//! The companion packs the message's rights and memory into a [`Parcel`] for the
//! stub, which sends the message and says how that went. The stub also passes on
//! the answer, and what is sent to the ports the message has rights to: see [`ports`].
//! See "Mach IPC" in docs/design/hypervisor-processes.md.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use crate::mach_msg::{
    BODY_SIZE, DESCRIPTOR_DISPOSITION, DESCRIPTOR_SIZE, HEADER_SIZE, MACH_MSG_OOL_DESCRIPTOR,
    MACH_MSG_PORT_DESCRIPTOR, MACH_MSG_SUCCESS, MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND,
    MACH_MSGH_BITS_COMPLEX, MACH_RCV_LARGE, MACH_RCV_MSG, MACH_RCV_TIMEOUT, MACH_RCV_TOO_LARGE,
    MACH_SEND_INVALID_DATA, MACH_SEND_MSG, MACH64_MSG_VECTOR, MSGH_ID, MSGV_DATA, MSGV_SEND_SIZE,
    MSGV_SIZE, OOL_DEALLOCATE, PORT_DESCRIPTOR_SIZE, TRAILER_SIZE_FIELD, descriptors,
    mach_msg2_trap, ool_unit, u32_at, u64_at,
};
use crate::stub::AUDIT_TOKEN_WORDS;

mod ports;

use ports::Ports;

const MACH_PORT_NULL: u32 = 0;
const MACH_PORT_DEAD: u32 = !0;
const MACH_PORT_RIGHT_RECEIVE: u32 = 1;
const MACH_PORT_RIGHT_DEAD_NAME: u32 = 4;
const MACH_PORT_TYPE_RECEIVE: u32 = 1 << (MACH_PORT_RIGHT_RECEIVE + 16);
const MACH_PORT_TYPE_DEAD_NAME: u32 = 1 << (MACH_PORT_RIGHT_DEAD_NAME + 16);
const MACH_MSG_TYPE_MAKE_SEND_ONCE: u8 = 21;
const MACH_MSG_TYPE_MOVE_SEND: u8 = 17;
const MACH_MSG_TYPE_MOVE_SEND_ONCE: u8 = 18;
const MACH_RCV_INTERRUPTED: u32 = 0x1000_4005;
const MACH_RCV_INTERRUPT: u64 = 0x400;
const MACH_RCV_VOUCHER: u64 = 0x800;
/// `MACH_RCV_TRAILER_ELEMENTS(MACH_RCV_TRAILER_AUDIT)`.
const MACH_RCV_AUDIT_TRAILER: u64 = 3 << 24;
/// Fields of `mach_msg_header_t`.
const MSGH_SIZE: usize = 4;
const MSGH_REMOTE: usize = 8;
const MSGH_LOCAL: usize = 12;
const MSGH_VOUCHER: usize = 16;
/// `mach_msg_audit_trailer_t` and its `msgh_sender` and `msgh_audit`.
const AUDIT_TRAILER_SIZE: usize = 52;
const TRAILER_SENDER: usize = 12;
const TRAILER_AUDIT_TOKEN: usize = 20;

const MACH_SEND_INVALID_DEST: u32 = 0x1000_0003;
const MACH_SEND_TIMED_OUT: u32 = 0x1000_0004;
const MACH_SEND_INVALID_RIGHT: u32 = 0x1000_000a;
const MACH_SEND_INTERRUPTED: u32 = 0x1000_0007;
const MACH_SEND_TIMEOUT: u64 = 0x10;
const MACH_SEND_NOTIFY: u64 = 0x80;
/// `MACH64_SEND_KOBJECT_CALL`: the destination is a kernel object.
const MACH64_SEND_KOBJECT_CALL: u64 = 1 << 33;
/// `MACH64_SEND_MQ_CALL`: it is a port with a queue.
const MACH64_SEND_MQ_CALL: u64 = 1 << 34;
/// `msgh_id` of the notification that a send-once right is gone unused.
const MACH_NOTIFY_SEND_ONCE: u32 = 71;
/// What the high half of the options says is about the send, but for the bit
/// that gives the format of the buffer.
const MACH64_SEND_OPTIONS: u64 = !0 << 32 & !MACH64_MSG_VECTOR;
/// Every `MACH_SEND_*` option, whether or not the stub is to use it.
const ALL_SEND_OPTIONS: u64 = MACH64_SEND_OPTIONS | 0xff_00f1;
/// The receive option that only goes with the send it waits on.
const MACH_RCV_SYNC_WAIT: u64 = 0x4000;
/// The options the stub sends with. Priority hints are left out, since they speak
/// of the sending thread, and so is `MACH_SEND_NOTIFY`: see [`arm_notification`].
const STUB_SEND_OPTIONS: u64 = MACH64_SEND_OPTIONS | MACH_SEND_MSG | MACH_SEND_TIMEOUT;

/// The stub has the companion's port as the first of its registered ports.
const RENDEZVOUS_PORTS: u32 = 1;
/// How long a new stub may take to say where it receives parcels.
const HELLO_TIMEOUT_MS: u32 = 10_000;
/// `msgh_id` of a parcel and of the stub's first message.
const PARCEL_ID: u32 = 0x5253_4d59;
const HELLO_ID: u32 = PARCEL_ID + 1;
/// Room for any trailer, after a message.
const MAX_TRAILER: usize = 128;
/// A receive buffer that fits most messages.
const USUAL_SIZE: usize = 16 << 10;
/// Stub threads kept waiting for the next parcel.
const IDLE_WORKERS: usize = 4;

unsafe extern "C" {
    static mach_task_self_: u32;
    static bootstrap_port: u32;
    fn mach_msg(
        msg: *mut u8,
        option: u32,
        send_size: u32,
        rcv_size: u32,
        rcv_name: u32,
        timeout: u32,
        notify: u32,
    ) -> u32;
    fn mig_get_reply_port() -> u32;
    fn mach_port_allocate(task: u32, right: u32, name: *mut u32) -> i32;
    fn mach_port_insert_right(task: u32, name: u32, port: u32, disposition: u32) -> i32;
    fn mach_port_mod_refs(task: u32, name: u32, right: u32, delta: i32) -> i32;
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
    fn mach_port_type(task: u32, name: u32, ty: *mut u32) -> i32;
    fn mach_ports_lookup(task: u32, ports: *mut *mut u32, count: *mut u32) -> i32;
    fn posix_spawnattr_set_registered_ports_np(
        attr: *mut libc::posix_spawnattr_t,
        ports: *mut u32,
        count: u32,
    ) -> libc::c_int;
}

fn this_task() -> u32 {
    // SAFETY: reads a process-global constant.
    unsafe { mach_task_self_ }
}

/// The `mach_port_type_t` of a name of this task's, 0 if it is none.
fn port_type(name: u32) -> u32 {
    let mut ty = 0;
    // SAFETY: a valid out-pointer.
    unsafe { mach_port_type(this_task(), name, &mut ty) };
    ty
}

/// Whether the guest's message `x`, to a port that is not a guest's, has to come
/// from its own task.
fn needs_identity(x: &[u64; 8]) -> bool {
    let ty = port_type(x[3] as u32);
    x[1] & MACH64_SEND_KOBJECT_CALL == 0
        && ty != 0
        && ty & (MACH_PORT_TYPE_RECEIVE | MACH_PORT_TYPE_DEAD_NAME) == 0
}

/// A message in the registers and buffers of `mach_msg2_trap`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Message {
    pub options: u64,
    pub bits: u32,
    pub id: u32,
    pub timeout: u64,
    /// The destination, the reply port and the voucher, each as `bits` says.
    pub ports: [u32; 3],
    /// The message with its header, which is the registers' to say.
    pub data: Vec<u8>,
    /// The auxiliary data of a message sent as a vector.
    pub aux: Vec<u8>,
    /// Which descriptors are for send rights to the guest's own ports. The stub puts
    /// rights to its own in their place.
    ///
    /// FIXME (ACCURACY): an out-of-line array of rights goes as it is, so the guest
    /// cannot answer what is sent to those.
    pub guest_ports: Vec<u32>,
}

const DESTINATION: usize = 0;
const REPLY: usize = 1;
const VOUCHER: usize = 2;
/// A parcel has a descriptor for the destination and one for where to answer it, then
/// the message's own. Its header carries the reply port and the voucher, the only
/// place the kernel takes a voucher.
const OWN_DESCRIPTORS: usize = 2;
/// Where each of [`Message::ports`] has its disposition in the header's bits.
const PORT_BITS: [u32; 3] = [0, 8, 16];
const PORT_BITS_MASK: u32 = 0x1f;
/// A parcel's words after its descriptors: the return code, bits, id and the sizes
/// of what follows, the options, the timeout, and how long `guest_ports` is.
const PARCEL_WORDS: usize = 10;

impl Message {
    /// The message whose trap arguments are `x`.
    pub fn new(x: &[u64; 8], data: &[u8], aux: &[u8]) -> Self {
        Message {
            options: x[1],
            bits: x[2] as u32,
            id: (x[4] >> 32) as u32,
            timeout: x[7],
            ports: [x[3] as u32, (x[3] >> 32) as u32, x[4] as u32],
            data: data.to_vec(),
            aux: aux.to_vec(),
            ..Default::default()
        }
    }

    fn empty() -> Self {
        Message {
            data: vec![0; HEADER_SIZE],
            ..Default::default()
        }
    }

    /// The trap arguments to send it with, `x` being those it was first sent with.
    pub fn arguments(&self, x: &[u64; 8]) -> [u64; 8] {
        let [remote, local, voucher] = self.ports.map(u64::from);
        [
            x[0],
            x[1],
            x[2] >> 32 << 32 | u64::from(self.bits),
            remote | local << 32,
            voucher | u64::from(self.id) << 32,
            x[5],
            x[6],
            x[7],
        ]
    }

    /// Set one of the ports, returning the name it replaces.
    fn set_port(&mut self, port: usize, name: u32, disposition: u8) -> u32 {
        self.bits &= !(PORT_BITS_MASK << PORT_BITS[port]);
        self.bits |= u32::from(disposition) << PORT_BITS[port];
        std::mem::replace(&mut self.ports[port], name)
    }

    fn disposition(&self, port: usize) -> u8 {
        (self.bits >> PORT_BITS[port] & PORT_BITS_MASK) as u8
    }

    /// The length of its descriptors, and how many there are.
    fn descriptors(&self) -> Option<(usize, u32)> {
        if self.bits & MACH_MSGH_BITS_COMPLEX == 0 {
            return Some((0, 0));
        }
        let all = descriptors(&self.data)?;
        let end = all.last().map_or(HEADER_SIZE + BODY_SIZE, |&(at, ty)| {
            at + descriptor_size(ty)
        });
        Some((end - HEADER_SIZE - BODY_SIZE, all.len() as u32))
    }

    /// A parcel for `to` that carries the message and `kr`, to be answered at
    /// `answer_to`. Its rights and memory go along: it can be sent once.
    fn pack(&self, kr: u32, to: u32, to_disposition: u8, answer_to: u32) -> Option<Vec<u8>> {
        let (len, count) = self.descriptors()?;
        let complex = self.bits & MACH_MSGH_BITS_COMPLEX != 0;
        let descriptors_at = HEADER_SIZE + if complex { BODY_SIZE } else { 0 };
        let bits = |port: usize| match self.ports[port] {
            MACH_PORT_NULL => 0,
            _ => u32::from(self.disposition(port)) << PORT_BITS[port],
        };
        let mut p = Vec::with_capacity(self.data.len() + self.aux.len() + MAX_TRAILER);
        for word in [
            MACH_MSGH_BITS_COMPLEX | u32::from(to_disposition) | bits(REPLY) | bits(VOUCHER),
            0,
            to,
            self.ports[REPLY],
            self.ports[VOUCHER],
            PARCEL_ID,
            count + OWN_DESCRIPTORS as u32,
        ] {
            p.extend(word.to_le_bytes());
        }
        let destination = self.disposition(DESTINATION);
        p.extend(port_descriptor(self.ports[DESTINATION], destination));
        p.extend(port_descriptor(answer_to, MACH_MSG_TYPE_MAKE_SEND_ONCE));
        p.extend(self.data.get(descriptors_at..descriptors_at + len)?);
        let inline = self.data.get(descriptors_at + len..)?;
        for word in [
            kr,
            self.bits,
            self.id,
            inline.len() as u32,
            self.aux.len() as u32,
            self.options as u32,
            (self.options >> 32) as u32,
            self.timeout as u32,
            (self.timeout >> 32) as u32,
            self.guest_ports.len() as u32,
        ]
        .into_iter()
        .chain(self.guest_ports.iter().copied())
        {
            p.extend(word.to_le_bytes());
        }
        p.extend(inline);
        p.extend(&self.aux);
        // A message's size is a multiple of the word size.
        p.resize(p.len().next_multiple_of(size_of::<u32>()), 0);
        let size = p.len() as u32;
        p[4..8].copy_from_slice(&size.to_le_bytes());
        Some(p)
    }

    /// The return code and message in a received parcel, and where to answer it. Every
    /// right in the message is now this task's to move on, and so is its memory.
    fn unpack(parcel: &[u8]) -> Option<(u32, Self, u32)> {
        let all = descriptors(parcel)?;
        let (own, sent) = all.split_at_checked(OWN_DESCRIPTORS)?;
        let [destination, answer_to] = [own[0].0, own[1].0];
        // The reply port's right arrives as the one to answer a message with.
        let ports = [destination, MSGH_REMOTE, MSGH_VOUCHER].map(|at| u32_at(parcel, at));
        let header = u32_at(parcel, 0);
        let dispositions = u32::from(parcel[destination + DESCRIPTOR_DISPOSITION])
            | (header & PORT_BITS_MASK) << PORT_BITS[REPLY]
            | header & PORT_BITS_MASK << PORT_BITS[VOUCHER];
        let start = HEADER_SIZE + BODY_SIZE + own.len() * PORT_DESCRIPTOR_SIZE;
        let end = all.last().map(|&(at, ty)| at + descriptor_size(ty))?;
        let words = parcel.get(end..end + PARCEL_WORDS * size_of::<u32>())?;
        let word = |i: usize| u32_at(words, i * size_of::<u32>());
        let long = |i: usize| u64_at(words, i * size_of::<u32>());
        let guest_ports = end + words.len();
        let inline = guest_ports.checked_add((word(9) as usize).checked_mul(size_of::<u32>())?)?;
        let aux = inline.checked_add(word(3) as usize)?;
        let kept = !PORT_BITS.iter().fold(0, |m, at| m | PORT_BITS_MASK << at);
        let mut message = Message {
            options: long(5),
            bits: word(1) & kept | dispositions,
            id: word(2),
            timeout: long(7),
            ports,
            data: vec![0; HEADER_SIZE],
            aux: parcel
                .get(aux..aux.checked_add(word(4) as usize)?)?
                .to_vec(),
            guest_ports: parcel
                .get(guest_ports..inline)?
                .chunks(size_of::<u32>())
                .map(|index| u32_at(index, 0))
                .collect(),
        };
        if message.bits & MACH_MSGH_BITS_COMPLEX != 0 {
            message.data.extend((sent.len() as u32).to_le_bytes());
        }
        message.data.extend(&parcel[start..end]);
        message.data.extend(parcel.get(inline..aux)?);
        message.give_memory()?;
        message.fill_header();
        Some((word(0), message, u32_at(parcel, answer_to)))
    }

    /// A received reply, to send on to a destination yet to be given. `None` for the
    /// kernel's word that there will be none.
    fn received(data: Vec<u8>) -> Option<Self> {
        let (bits, id) = (u32_at(&data, 0), u32_at(&data, MSGH_ID));
        if id == MACH_NOTIFY_SEND_ONCE {
            return None;
        }
        let mut message = Message {
            options: MACH_SEND_MSG | MACH64_SEND_MQ_CALL,
            bits: bits & (MACH_MSGH_BITS_COMPLEX | PORT_BITS_MASK << PORT_BITS[VOUCHER]),
            id,
            ports: [MACH_PORT_NULL, MACH_PORT_NULL, u32_at(&data, MSGH_VOUCHER)],
            data,
            ..Default::default()
        };
        message.give_memory()?;
        Some(message)
    }

    /// Find the send rights to this task's own ports, which are the guest's. None are to
    /// launchd, which gives them to whoever looks them up: another guest has to find
    /// the port itself, since guests send to each other without their stubs.
    ///
    /// FIXME (ACCURACY): so a host process that looks one up can get answers from both
    /// the stub and the companion.
    fn mark_guest_ports(&mut self) {
        self.guest_ports.clear();
        // SAFETY: libSystem sets it before `main`, and nothing here does after.
        let launchd = unsafe { bootstrap_port };
        if self.bits & MACH_MSGH_BITS_COMPLEX == 0 || self.ports[DESTINATION] == launchd {
            return;
        }
        for (i, (at, ty)) in descriptors(&self.data)
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let carries_send = *ty == MACH_MSG_PORT_DESCRIPTOR
                && matches!(
                    self.data[at + DESCRIPTOR_DISPOSITION],
                    MACH_MSG_TYPE_MOVE_SEND | MACH_MSG_TYPE_COPY_SEND | MACH_MSG_TYPE_MAKE_SEND
                );
            if carries_send && port_type(u32_at(&self.data, *at)) & MACH_PORT_TYPE_RECEIVE != 0 {
                self.guest_ports.push(i as u32);
            }
        }
    }

    /// Have its out-of-line memory, which this task received, leave the task with it.
    fn give_memory(&mut self) -> Option<()> {
        if self.bits & MACH_MSGH_BITS_COMPLEX != 0 {
            for (at, ty) in descriptors(&self.data)? {
                if ool_unit(ty).is_some() {
                    self.data[at + OOL_DEALLOCATE] = 1;
                }
            }
        }
        Some(())
    }

    /// Write the header into the data, where a receiver of the buffer looks for it.
    fn fill_header(&mut self) {
        let size = self.data.len() as u32;
        let [remote, local, voucher] = self.ports;
        for (i, word) in [self.bits, size, remote, local, voucher, self.id]
            .into_iter()
            .enumerate()
        {
            self.data[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
    }

    /// [`Self::send`] until that is not cut short, as libc does. A signal in a stub is
    /// the guest's to take, not this send's to heed.
    fn send_uninterrupted(&mut self) -> u32 {
        loop {
            match self.send() {
                MACH_SEND_INTERRUPTED => {}
                kr => return kr,
            }
        }
    }

    /// Send it from this task, as the guest asked but for what `STUB_SEND_OPTIONS`
    /// leaves out. On a refusal the buffer is as the kernel left it, which hands the
    /// rights back with new names and dispositions.
    fn send(&mut self) -> u32 {
        let options = self.options & (STUB_SEND_OPTIONS | MACH64_MSG_VECTOR);
        let count = self.descriptors().map_or(0, |(_, count)| count);
        let vector = self.options & MACH64_MSG_VECTOR != 0;
        let mut vectors = [0u8; 2 * MSGV_SIZE];
        for (i, part) in [&mut self.data, &mut self.aux].into_iter().enumerate() {
            let at = i * MSGV_SIZE;
            vectors[at + MSGV_DATA..][..8]
                .copy_from_slice(&(part.as_mut_ptr() as u64).to_le_bytes());
            vectors[at + MSGV_SEND_SIZE..][..4].copy_from_slice(&(part.len() as u32).to_le_bytes());
        }
        // With a vector, the size is the number of its parts.
        let (data, size) = match vector {
            true => (vectors.as_mut_ptr(), 1 + u64::from(!self.aux.is_empty())),
            false => (self.data.as_mut_ptr(), self.data.len() as u64),
        };
        let mut x = self.arguments(&[0; 8]);
        x[2] |= size << 32;
        // SAFETY: the buffers are live and as long as said.
        let kr = unsafe {
            mach_msg2_trap(
                data,
                options,
                x[2],
                x[3],
                x[4],
                u64::from(count),
                0,
                self.timeout,
            )
        } as u32;
        if kr != MACH_MSG_SUCCESS && returns_message(kr) {
            self.bits = u32_at(&self.data, 0);
            self.ports = [MSGH_REMOTE, MSGH_LOCAL, MSGH_VOUCHER].map(|at| u32_at(&self.data, at));
        }
        kr
    }
}

/// Whether a send that failed with `kr` had taken the message's rights, and so left
/// them in the buffer again.
pub fn returns_message(kr: u32) -> bool {
    const MACH_SEND_NO_BUFFER: u32 = 0x1000_000d;
    matches!(
        kr,
        MACH_SEND_TIMED_OUT | MACH_SEND_INTERRUPTED | MACH_SEND_NO_BUFFER
    )
}

fn descriptor_size(ty: u8) -> usize {
    match ty {
        MACH_MSG_PORT_DESCRIPTOR => PORT_DESCRIPTOR_SIZE,
        _ => DESCRIPTOR_SIZE,
    }
}

fn port_descriptor(port: u32, disposition: u8) -> [u8; PORT_DESCRIPTOR_SIZE] {
    let mut d = [0; PORT_DESCRIPTOR_SIZE];
    d[..4].copy_from_slice(&port.to_le_bytes());
    d[DESCRIPTOR_DISPOSITION] = disposition;
    d
}

/// The `mach_port_options_t.flags` to make a port with for a process with a relay. The
/// receive right of a connection port moves once, to the service, which leaves no move
/// for the stub's share of the way.
///
/// FIXME (ACCURACY): so the kernel does not tie the port to the service it is for.
pub fn constructible_flags(flags: u32) -> u32 {
    /// `MPO_PORT_TYPE_MASK`, `MPO_CONNECTION_PORT` and `MPO_PORT`.
    const PORT_TYPE_MASK: u32 = 0x1dc00;
    const CONNECTION_PORT: u32 = 0x800;
    const PORT: u32 = 0;
    match flags & PORT_TYPE_MASK {
        CONNECTION_PORT => flags & !PORT_TYPE_MASK | PORT,
        _ => flags,
    }
}

/// The trap arguments for the receive that was to follow the send in `x`.
pub fn receive_only(x: &[u64; 8]) -> [u64; 8] {
    let mut x = *x;
    x[1] &= !(ALL_SEND_OPTIONS | MACH_RCV_SYNC_WAIT);
    (x[2], x[3], x[4]) = (0, 0, 0);
    // The receive right is in the high half; the low one counts sent descriptors.
    x[5] = x[5] >> 32 << 32;
    x
}

/// What became of a message offered to a [`Relay`].
#[derive(Debug)]
pub enum Outcome {
    /// It is for a guest or the kernel, so the caller is to send it.
    NotTaken,
    Sent,
    /// It cannot be sent, for the reason given. The caller must not try: a service that
    /// hears from two tasks on one connection takes the second for an impostor.
    Failed(u32),
    /// As `Failed`, but the kernel had taken the message. It is the caller's again, its
    /// rights under names that may be new.
    Refused(u32, Message),
}

/// The companion's end: where a stub receives parcels.
pub struct Relay {
    /// The port the stub was given, to say that at.
    rendezvous: u32,
    stub: OnceLock<Option<u32>>,
}

impl Relay {
    /// A relay for a stub about to be spawned with `attr`.
    pub fn for_spawn(attr: &mut libc::posix_spawnattr_t) -> Result<Self, i32> {
        let mut rendezvous = 0;
        // SAFETY: a valid out-pointer.
        if unsafe { mach_port_allocate(this_task(), MACH_PORT_RIGHT_RECEIVE, &mut rendezvous) } != 0
        {
            return Err(libc::EAGAIN);
        }
        let relay = Relay {
            rendezvous,
            stub: OnceLock::new(),
        };
        let mut ports = [rendezvous];
        // SAFETY: makes a right from the receive right above, for the attributes to
        // name until the spawn. They hold their own copy of the array.
        let r = unsafe {
            mach_port_insert_right(
                this_task(),
                rendezvous,
                rendezvous,
                u32::from(MACH_MSG_TYPE_MAKE_SEND),
            );
            posix_spawnattr_set_registered_ports_np(attr, ports.as_mut_ptr(), RENDEZVOUS_PORTS)
        };
        if r == 0 { Ok(relay) } else { Err(r) }
    }

    /// Where the stub receives, once it has said so.
    fn stub(&self) -> Option<u32> {
        *self.stub.get_or_init(|| {
            let mut hello = vec![0; HEADER_SIZE + BODY_SIZE + PORT_DESCRIPTOR_SIZE + MAX_TRAILER];
            // SAFETY: `hello` is as long as said.
            let kr = unsafe {
                mach_msg(
                    hello.as_mut_ptr(),
                    (MACH_RCV_MSG | MACH_RCV_TIMEOUT) as u32,
                    0,
                    hello.len() as u32,
                    self.rendezvous,
                    HELLO_TIMEOUT_MS,
                    MACH_PORT_NULL,
                )
            };
            if kr != MACH_MSG_SUCCESS || u32_at(&hello, MSGH_ID) != HELLO_ID {
                eprintln!(
                    "rosemary-hv: a guest process's stub does not answer ({kr:#x}); \
                     host services will take its messages for pid {}'s",
                    std::process::id()
                );
                return None;
            }
            Some(u32_at(&hello, HEADER_SIZE + BODY_SIZE))
        })
    }

    /// Have the stub send `message`, whose trap arguments are `x`. Gives up once
    /// `ending` says the calling thread is to end.
    pub fn send(&self, x: &[u64; 8], message: &Message, ending: impl Fn() -> bool) -> Outcome {
        match needs_identity(x) {
            true => self.deliver(message, ending),
            false => Outcome::NotTaken,
        }
    }

    /// Have the stub send `message`, wherever it goes.
    pub fn deliver(&self, message: &Message, ending: impl Fn() -> bool) -> Outcome {
        let mut message = message.clone();
        message.mark_guest_ports();
        let outcome = self.hand_over(&message, &ending);
        match outcome {
            Outcome::Refused(MACH_SEND_TIMED_OUT, back)
                if message.options & MACH_SEND_NOTIFY != 0 =>
            {
                let mut back = back;
                back.mark_guest_ports();
                arm_notification(back.ports[DESTINATION]);
                // The queue may have had room again before that.
                self.hand_over(&back, &ending)
            }
            outcome => outcome,
        }
    }

    fn hand_over(&self, message: &Message, ending: &impl Fn() -> bool) -> Outcome {
        let Some(stub) = self.stub() else {
            return Outcome::Failed(MACH_SEND_INVALID_DEST);
        };
        // SAFETY: the calling thread's own reply port.
        let reply = unsafe { mig_get_reply_port() };
        let Some(mut parcel) = message.pack(0, stub, MACH_MSG_TYPE_COPY_SEND, reply) else {
            return Outcome::Failed(MACH_SEND_INVALID_DATA);
        };
        // SAFETY: `parcel` is as long as said.
        let kr = unsafe {
            mach_msg(
                parcel.as_mut_ptr(),
                MACH_SEND_MSG as u32,
                parcel.len() as u32,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            )
        };
        if kr == MACH_SEND_INVALID_RIGHT
            && message.disposition(DESTINATION) == MACH_MSG_TYPE_MOVE_SEND_ONCE
        {
            // This task received what it answers, not the stub, and only the task that
            // did can answer a thread that waits at its special reply port.
            return Outcome::NotTaken;
        }
        if kr != MACH_MSG_SUCCESS {
            if kr != MACH_SEND_INVALID_DEST {
                eprintln!(
                    "[hv] a stub cannot be given message {:#x} to send ({kr:#x})",
                    message.id
                );
            }
            return Outcome::Failed(kr);
        }
        let Some(answer) = receive(reply, ending) else {
            return Outcome::Sent;
        };
        // Anything else is the kernel's word that the stub died with the message.
        if u32_at(&answer.message, MSGH_ID) != PARCEL_ID {
            return Outcome::Sent;
        }
        match Message::unpack(&answer.message) {
            Some((MACH_MSG_SUCCESS, ..)) | None => Outcome::Sent,
            Some((kr, message, _)) => Outcome::Refused(kr, message),
        }
    }
}

/// Have the kernel notify the guest, which asked to hear of it, once `port` has room.
/// Only a send arms that, so this makes one that fails right after its header is read.
fn arm_notification(port: u32) {
    const MACH_MSG_VIRTUAL_COPY: u32 = 1 << 8;
    const OOL_DESCRIPTOR: u32 = (MACH_MSG_OOL_DESCRIPTOR as u32) << 24;
    const SIZE: u32 = (HEADER_SIZE + BODY_SIZE + DESCRIPTOR_SIZE) as u32;
    let unmapped = u64::MAX << 32;
    let mut words = [
        MACH_MSGH_BITS_COMPLEX | u32::from(MACH_MSG_TYPE_COPY_SEND),
        SIZE,
        port,
        MACH_PORT_NULL,
        MACH_PORT_NULL,
        0,
        1,
        unmapped as u32,
        (unmapped >> 32) as u32,
        MACH_MSG_VIRTUAL_COPY | OOL_DESCRIPTOR,
        1,
    ];
    // SAFETY: `words` is `SIZE` bytes. The kernel checks the address it names.
    unsafe {
        mach_msg(
            words.as_mut_ptr().cast(),
            (MACH_SEND_MSG | MACH_SEND_TIMEOUT | MACH_SEND_NOTIFY) as u32,
            SIZE,
            0,
            MACH_PORT_NULL,
            0,
            MACH_PORT_NULL,
        )
    };
}

impl Drop for Relay {
    fn drop(&mut self) {
        // SAFETY: rights taken in `for_spawn` and `stub`, used no more.
        unsafe {
            if let Some(Some(stub)) = self.stub.get() {
                mach_port_deallocate(this_task(), *stub);
            }
            mach_port_deallocate(this_task(), self.rendezvous);
            mach_port_mod_refs(this_task(), self.rendezvous, MACH_PORT_RIGHT_RECEIVE, -1);
        }
    }
}

/// A received message and its trailer.
struct Received {
    message: Vec<u8>,
    trailer: Vec<u8>,
}

/// The next message at `port`, or `None` if `ending` says so when interrupted.
fn receive(port: u32, ending: &impl Fn() -> bool) -> Option<Received> {
    let mut buffer = vec![0; USUAL_SIZE];
    loop {
        // SAFETY: `buffer` is as long as said.
        let kr = unsafe {
            mach_msg(
                buffer.as_mut_ptr(),
                (MACH_RCV_MSG
                    | MACH_RCV_LARGE
                    | MACH_RCV_INTERRUPT
                    | MACH_RCV_VOUCHER
                    | MACH_RCV_AUDIT_TRAILER) as u32,
                0,
                buffer.len() as u32,
                port,
                0,
                MACH_PORT_NULL,
            )
        };
        match kr {
            MACH_MSG_SUCCESS => {
                let size = u32_at(&buffer, MSGH_SIZE) as usize;
                let trailer_size = u32_at(&buffer, size + TRAILER_SIZE_FIELD) as usize;
                let trailer = buffer[size..size + trailer_size].to_vec();
                buffer.truncate(size);
                return Some(Received {
                    message: buffer,
                    trailer,
                });
            }
            MACH_RCV_TOO_LARGE => {
                buffer.resize(u32_at(&buffer, MSGH_SIZE) as usize + MAX_TRAILER, 0)
            }
            MACH_RCV_INTERRUPTED if !ending() => {}
            _ => return None,
        }
    }
}

/// The stub's end: send what the companion asks for, on threads of its own.
pub fn serve() -> Result<(), u32> {
    let (mut ports, mut count, mut own) = (core::ptr::null_mut(), 0, 0);
    // SAFETY: valid out-pointers.
    let kr = unsafe { mach_ports_lookup(this_task(), &mut ports, &mut count) };
    if kr != 0 || count < RENDEZVOUS_PORTS {
        return Err(kr as u32);
    }
    // SAFETY: the kernel mapped `count` names there; a valid out-pointer.
    let (rendezvous, kr) = unsafe {
        (
            *ports,
            mach_port_allocate(this_task(), MACH_PORT_RIGHT_RECEIVE, &mut own),
        )
    };
    if kr != 0 {
        return Err(kr as u32);
    }
    let mut hello = Vec::new();
    let size = HEADER_SIZE + BODY_SIZE + PORT_DESCRIPTOR_SIZE;
    for word in [
        MACH_MSGH_BITS_COMPLEX | u32::from(MACH_MSG_TYPE_COPY_SEND),
        size as u32,
        rendezvous,
        MACH_PORT_NULL,
        MACH_PORT_NULL,
        HELLO_ID,
        1,
    ] {
        hello.extend(word.to_le_bytes());
    }
    hello.extend(port_descriptor(own, MACH_MSG_TYPE_MAKE_SEND));
    // SAFETY: `hello` is `size` bytes.
    let kr = unsafe {
        mach_msg(
            hello.as_mut_ptr(),
            MACH_SEND_MSG as u32,
            size as u32,
            0,
            MACH_PORT_NULL,
            0,
            MACH_PORT_NULL,
        )
    };
    if kr != MACH_MSG_SUCCESS {
        return Err(kr);
    }
    start_worker(own, &Arc::default(), &Ports::start()?);
    Ok(())
}

/// Start a thread that serves parcels at `port`. `idle` counts those waiting for one:
/// a send may wait for its receiver for long, and others must not wait for that.
fn start_worker(port: u32, idle: &Arc<AtomicUsize>, ports: &Arc<Ports>) {
    idle.fetch_add(1, Ordering::SeqCst);
    let idle = idle.clone();
    let ports = ports.clone();
    start_thread(move || {
        while let Some(parcel) = receive(port, &|| false) {
            if idle.fetch_sub(1, Ordering::SeqCst) == 1 {
                start_worker(port, &idle, &ports);
            }
            serve_parcel(&parcel.message, &ports);
            if idle.fetch_add(1, Ordering::SeqCst) >= IDLE_WORKERS {
                idle.fetch_sub(1, Ordering::SeqCst);
                return;
            }
        }
    });
}

fn start_thread(run: impl FnOnce() + Send + 'static) {
    let started = std::thread::Builder::new().name("relay".into()).spawn(run);
    if let Err(e) = started {
        eprintln!("rosemary-hv: no thread to send a guest's messages on: {e}");
        std::process::exit(1);
    }
}

fn serve_parcel(parcel: &[u8], ports: &Ports) {
    let Some((_, mut message, answer_to)) = Message::unpack(parcel) else {
        return;
    };
    let reply = ports.stand_in(&mut message);
    let kr = message.send_uninterrupted();
    if kr == MACH_MSG_SUCCESS {
        message = Message::empty();
    } else {
        ports.withdraw(reply, &mut message, returns_message(kr));
    }
    answer(&message, kr, answer_to);
}

/// The auxiliary data of a message that the stub passes on: `mach_msg_aux_header_t`, a
/// mark, and the audit trailer of the message as the stub received it.
pub const ORIGIN_SIZE: usize = AUX_HEADER_SIZE + size_of::<u32>() + AUDIT_TRAILER_SIZE;
/// `sizeof(mach_msg_aux_header_t)`, whose first word is the size of it all.
const AUX_HEADER_SIZE: usize = 8;
const ORIGIN_MARK: u32 = 0x5253_4d4f;

fn origin(trailer: &[u8; AUDIT_TRAILER_SIZE]) -> Vec<u8> {
    let words = [ORIGIN_SIZE as u32, 0, ORIGIN_MARK];
    let mut aux: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    aux.extend(trailer);
    aux
}

/// Have `msg`, which came with its trailer and `aux` from the stub with the audit token
/// `stub`, name the task that sent it to the stub. Returns whether `aux` says that.
///
/// FIXME (ACCURACY): a guest that asks for the security token alone gets the stub's,
/// since anyone could have written `aux`.
pub fn restore_sender(msg: &mut [u8], aux: &[u8], stub: &[u32; AUDIT_TOKEN_WORDS]) -> bool {
    const WORD: usize = size_of::<u32>();
    let Some(aux) = aux.get(..ORIGIN_SIZE) else {
        return false;
    };
    if u32_at(aux, 0) != ORIGIN_SIZE as u32 || u32_at(aux, AUX_HEADER_SIZE) != ORIGIN_MARK {
        return false;
    }
    let size = u32_at(msg, MSGH_SIZE) as usize;
    let Some(trailer) = msg.get_mut(size..size + AUDIT_TRAILER_SIZE) else {
        return true;
    };
    let is_stubs = |(i, &word)| u32_at(trailer, TRAILER_AUDIT_TOKEN + i * WORD) == word;
    if u32_at(trailer, TRAILER_SIZE_FIELD) as usize >= AUDIT_TRAILER_SIZE
        && stub.iter().enumerate().all(is_stubs)
    {
        let original = &aux[AUX_HEADER_SIZE + WORD..];
        trailer[TRAILER_SENDER..].copy_from_slice(&original[TRAILER_SENDER..]);
    }
    true
}

/// Tell the companion's thread at `to` that its message met with `kr`.
fn answer(message: &Message, kr: u32, to: u32) {
    let Some(mut answer) = message.pack(kr, to, MACH_MSG_TYPE_MOVE_SEND_ONCE, MACH_PORT_NULL)
    else {
        return;
    };
    // SAFETY: `answer` is as long as said. If the companion's thread is gone, so is
    // whoever would look at the result.
    unsafe {
        mach_msg(
            answer.as_mut_ptr(),
            MACH_SEND_MSG as u32,
            answer.len() as u32,
            0,
            MACH_PORT_NULL,
            0,
            MACH_PORT_NULL,
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchd_gets_the_guests_own_ports() {
        let mut port = MACH_PORT_NULL;
        // SAFETY: a valid out-pointer.
        unsafe { mach_port_allocate(this_task(), MACH_PORT_RIGHT_RECEIVE, &mut port) };
        let mut message = Message::empty();
        message.bits = MACH_MSGH_BITS_COMPLEX;
        message.data.extend(1u32.to_le_bytes());
        message
            .data
            .extend(port_descriptor(port, MACH_MSG_TYPE_MAKE_SEND));
        // SAFETY: set before `main`.
        let launchd = unsafe { bootstrap_port };

        message.ports[DESTINATION] = this_task();
        message.mark_guest_ports();
        assert_eq!(message.guest_ports, [0]);
        message.ports[DESTINATION] = launchd;
        message.mark_guest_ports();
        assert_eq!(message.guest_ports, []);
    }
}
