use std::ffi::c_void;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::Arc;

use super::kern::*;
use super::space::{self, MACH_PORT_DEAD, MACH_PORT_NULL, Name};
use super::wire::{self, Datagram, MAX_RIGHTS, Receiver};

#[cfg(all(test, target_os = "linux"))]
mod audit_tests;
#[cfg(test)]
mod memory_tests;
mod trailer;

/// `MACH_MSG_TYPE_*`, the dispositions a header field or descriptor can carry.
pub const MOVE_RECEIVE: u32 = 16;
pub const MOVE_SEND: u32 = 17;
pub const MOVE_SEND_ONCE: u32 = 18;
pub const COPY_SEND: u32 = 19;
pub const MAKE_SEND: u32 = 20;
pub const MAKE_SEND_ONCE: u32 = 21;

/// `MACH_MSGH_BITS_*`.
const BITS_COMPLEX: u32 = 0x8000_0000;
const BITS_PORTS_MASK: u32 = 0x1f;
const BITS_LOCAL_SHIFT: u32 = 8;

/// `MACH_SEND_MSG` and friends, from `<mach/message.h>`.
const SEND_MSG: i32 = 0x0000_0001;
const RCV_MSG: i32 = 0x0000_0002;
const RCV_LARGE: i32 = 0x0000_0004;
const SEND_TIMEOUT: i32 = 0x0000_0010;
const RCV_TIMEOUT: i32 = 0x0000_0100;
/// The type byte is at offset 11 of *every* 64-bit descriptor, whatever its
/// kind and whatever its length - the headers lay the bitfields out that way on
/// purpose, so a reader can tell what it is looking at before it knows how far
/// to step. That is what makes refusing an unknown descriptor possible without
/// first knowing its size.
const DESCRIPTOR_TYPE_AT: usize = 11;
/// The disposition byte, one before it.
const DESCRIPTOR_DISPOSITION_AT: usize = 10;
const DESCRIPTOR_PORT: u8 = 0;
const DESCRIPTOR_OOL: u8 = 1;
const DESCRIPTOR_OOL_PORTS: u8 = 2;
const DESCRIPTOR_OOL_VOLATILE: u8 = 3;
const OOL_DESCRIPTOR: usize = 16;
const OOL_DEALLOCATE_AT: usize = 8;
const OOL_COPY_AT: usize = 9;
const OOL_SIZE_AT: usize = 12;
const PHYSICAL_COPY: u8 = 0;
const VIRTUAL_COPY: u8 = 1;

/// `mach_msg_header_t`, `mach_msg_body_t` and `mach_msg_port_descriptor_t`, in
/// bytes. All three are the same size on x86-64 and arm64.
const HEADER: usize = 24;
const BODY: usize = 4;
const DESCRIPTOR: usize = 12;

/// Minimum `mach_msg_trailer_t`, used by the default-trailer regressions.
#[cfg(test)]
const TRAILER: usize = 8;

/// The envelope that crosses the socket, in front of the message's own bytes.
mod envelope {
    pub const MAGIC: u32 = 0x3372_4d43;
    pub const VERSION: u32 = 4;
    /// Fixed part: magic, version, bits, id, descriptor count, payload length,
    /// then the reply reference.
    pub const FIXED: usize = 24 + super::REFERENCE;
}

/// Version 4 adds the IOSurface backing right; the fixed layout is unchanged.
const REFERENCE: usize = 40;
const MEMORY_IS_COPY: u32 = 1;

/// What a [`Reference`] refers to.
mod refkind {
    pub const NONE: u8 = 0;
    /// A send capability: the receiver may send to `address`.
    pub const SEND: u8 = 1;
    /// A receive right, whose socket is the descriptor at `fd_index`.
    pub const RECEIVE: u8 = 2;
    /// A right whose port is gone.
    pub const DEAD: u8 = 3;
    pub const MEMORY: u8 = 4;
    pub const OUT_OF_LINE: u8 = 5;
    pub const TASK: u8 = 6;
    pub const FILEPORT: u8 = 7;
    pub const IOSURFACE: u8 = 8;
    pub const THREAD: u8 = 9;
    pub const PORT_ARRAY: u8 = 10;
}

#[derive(Clone, Copy)]
struct Reference {
    kind: u8,
    /// The disposition the *receiver* sees, which is always a `MOVE_`: a right
    /// that has arrived has already been transferred.
    disposition: u8,
    /// The descriptor that travelled with this right: a receive right's port,
    /// or a send right's claim on the port. `-1` for none.
    fd_index: i16,
    /// For a receive right, what follows its port in the descriptors: whether its
    /// listener does, how many claims on it do, and whether those are all of
    /// them.
    listener: bool,
    claims: u16,
    complete: bool,
    queue_parts: u8,
    address: u64,
    offset: u64,
    size: u64,
    protection: i32,
    memory_flags: u32,
}

impl Reference {
    const NONE: Reference = Reference {
        kind: refkind::NONE,
        disposition: 0,
        fd_index: -1,
        listener: false,
        claims: 0,
        complete: false,
        queue_parts: 0,
        address: 0,
        offset: 0,
        size: 0,
        protection: 0,
        memory_flags: 0,
    };

    fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.kind);
        out.push(self.disposition);
        out.extend_from_slice(&self.fd_index.to_le_bytes());
        let extra = u32::from(self.claims)
            | u32::from(self.listener) << 16
            | u32::from(self.complete) << 17
            | u32::from(self.queue_parts) << 18;
        out.extend_from_slice(&extra.to_le_bytes());
        out.extend_from_slice(&self.address.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.protection.to_le_bytes());
        out.extend_from_slice(&self.memory_flags.to_le_bytes());
    }

    fn decode(bytes: &[u8]) -> Option<Reference> {
        let bytes: &[u8; REFERENCE] = bytes.get(..REFERENCE)?.try_into().ok()?;
        let extra = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        Some(Reference {
            kind: bytes[0],
            disposition: bytes[1],
            fd_index: i16::from_le_bytes([bytes[2], bytes[3]]),
            listener: extra & 1 << 16 != 0,
            claims: (extra & 0xffff) as u16,
            complete: extra & 1 << 17 != 0,
            queue_parts: ((extra >> 18) & 7) as u8,
            address: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
            offset: u64::from_le_bytes(bytes[16..24].try_into().ok()?),
            size: u64::from_le_bytes(bytes[24..32].try_into().ok()?),
            protection: i32::from_le_bytes(bytes[32..36].try_into().ok()?),
            memory_flags: u32::from_le_bytes(bytes[36..40].try_into().ok()?),
        })
    }

    /// Put this reference into the receiving task's space and answer with the
    /// name it got.
    fn adopt(&self, message: &mut Datagram) -> Result<Name, i32> {
        if self.kind == refkind::MEMORY {
            if self.disposition as u32 != MOVE_SEND || self.memory_flags & !MEMORY_IS_COPY != 0 {
                return Err(MACH_RCV_BODY_ERROR);
            }
            let index = usize::try_from(self.fd_index).map_err(|_| MACH_RCV_BODY_ERROR)?;
            let fd = message.take_fd(index).ok_or(MACH_RCV_BODY_ERROR)?;
            let entry = super::entry::adopt(
                self.address,
                unsafe { OwnedFd::from_raw_fd(fd) },
                self.offset,
                self.size,
                self.protection,
                self.memory_flags & MEMORY_IS_COPY != 0,
            )?;
            return space::insert_memory(entry);
        }
        if matches!(self.kind, refkind::TASK | refkind::THREAD) {
            if self.disposition as u32 != MOVE_SEND
                || self.fd_index != -1
                || self.listener
                || self.claims != 0
                || self.complete
                || self.queue_parts != 0
                || self.size != 0
                || self.protection != 0
                || self.memory_flags != 0
            {
                return Err(MACH_RCV_BODY_ERROR);
            }
            let pid = i32::try_from(self.address).map_err(|_| MACH_RCV_BODY_ERROR)?;
            return if self.kind == refkind::TASK {
                Ok(space::insert_task(pid, self.offset))
            } else {
                let tid = i32::try_from(self.offset).map_err(|_| MACH_RCV_BODY_ERROR)?;
                Ok(space::insert_thread(pid, tid))
            };
        }
        if self.kind == refkind::FILEPORT {
            if self.disposition as u32 != MOVE_SEND
                || self.listener
                || self.claims != 0
                || self.complete
                || self.queue_parts != 0
                || self.offset != 0
                || self.size != 0
                || self.protection != 0
            {
                return Err(MACH_RCV_BODY_ERROR);
            }
            let index = usize::try_from(self.fd_index).map_err(|_| MACH_RCV_BODY_ERROR)?;
            let fd = message.take_fd(index).ok_or(MACH_RCV_BODY_ERROR)?;
            let fileport = super::fileport::adopt(
                self.address,
                unsafe { OwnedFd::from_raw_fd(fd) },
                self.memory_flags,
            )?;
            return Ok(space::insert_fileport(fileport));
        }
        if self.kind == refkind::IOSURFACE {
            if self.disposition as u32 != MOVE_SEND
                || self.listener
                || self.claims != 0
                || self.complete
                || self.queue_parts != 0
                || self.offset != 0
                || self.protection != 0
                || self.memory_flags != 0
            {
                return Err(MACH_RCV_BODY_ERROR);
            }
            let index = usize::try_from(self.fd_index).map_err(|_| MACH_RCV_BODY_ERROR)?;
            let fd = message.take_fd(index).ok_or(MACH_RCV_BODY_ERROR)?;
            let port = super::iosurface::adopt(
                self.address,
                unsafe { OwnedFd::from_raw_fd(fd) },
                self.size,
            )?;
            return space::insert_iosurface(port);
        }
        Ok(match self.kind {
            refkind::SEND => match self.disposition as u32 {
                MOVE_SEND_ONCE => space::insert_send_once(self.address),
                _ => {
                    let claim = usize::try_from(self.fd_index)
                        .ok()
                        .and_then(|index| message.take_fd(index))
                        // SAFETY: a descriptor that arrived over `SCM_RIGHTS`,
                        // now owned by this process.
                        .map(|fd| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
                    space::insert_send_with(self.address, claim)
                }
            },
            refkind::RECEIVE => match message.take_fd(self.fd_index.max(0) as usize) {
                Some(fd) => {
                    let base = self.fd_index.max(0) as usize;
                    let queue_parts: Vec<_> = (0..self.queue_parts as usize)
                        .filter_map(|i| message.take_fd(base + 1 + i))
                        .collect();
                    let listener_at = base + 1 + self.queue_parts as usize;
                    let senders = if self.listener {
                        message.take_fd(listener_at).unwrap_or(-1)
                    } else {
                        -1
                    };
                    let claims_at = listener_at + usize::from(self.listener);
                    let claims: Vec<_> = (0..self.claims as usize)
                        .filter_map(|i| message.take_fd(claims_at + i))
                        .collect();
                    let complete = self.complete && claims.len() == self.claims as usize;
                    // SAFETY: owned receive-transport descriptors carried by this reference.
                    match unsafe {
                        Receiver::adopt(fd, senders, claims, complete, self.address, queue_parts)
                    } {
                        Ok(receiver) => space::insert_receive(receiver),
                        Err(_) => MACH_PORT_DEAD,
                    }
                }
                // The sender said a right was coming and none did. The name it
                // would have had is dead rather than null, so a caller that
                // sends to it is told the port is gone.
                None => MACH_PORT_DEAD,
            },
            refkind::DEAD => MACH_PORT_DEAD,
            _ => MACH_PORT_NULL,
        })
    }
}

/// A right taken out of this task's space for a send that has not happened yet.
///
/// Held rather than consumed immediately because a failed send has not used the
/// right: Mach leaves the caller holding exactly what it had, and so does this.
enum Pending {
    /// Nothing to undo: `MAKE_SEND` and `COPY_SEND` leave the original in place.
    Copied,
    /// A name to release once the message is away.
    Moved(Name),
    /// A receive right already out of the space, with the descriptors to send:
    /// the port, and its listener or `-1`.
    Receive {
        name: Name,
        moved: wire::Moved,
        address: u64,
    },
    Memory {
        entry: Arc<super::entry::Entry>,
        moved: Option<Name>,
    },
    Fileport {
        fileport: Arc<super::fileport::Fileport>,
        moved: Option<Name>,
    },
    IOSurface {
        port: Arc<super::iosurface::Port>,
        moved: Option<Name>,
    },
    OutOfLine {
        snapshot: super::entry::Snapshot,
    },
}

impl Pending {
    /// The send failed: put back whatever was taken.
    fn restore(self) {
        match self {
            Pending::Copied
            | Pending::Moved(_)
            | Pending::Memory { .. }
            | Pending::Fileport { .. }
            | Pending::IOSurface { .. }
            | Pending::OutOfLine { .. } => {}
            Pending::Receive {
                name,
                moved,
                address,
            } => {
                // SAFETY: the descriptors taken out of the space above, never
                // handed to anything else.
                if let Ok(receiver) = unsafe {
                    Receiver::adopt(
                        moved.fd,
                        moved.senders,
                        moved.claims,
                        moved.complete,
                        address,
                        moved.queue,
                    )
                } {
                    space::restore_receive(name, receiver);
                }
            }
        }
    }

    /// The send succeeded: consume what the disposition said it would.
    fn commit(self) {
        match self {
            Pending::Copied => {}
            Pending::Moved(name) => {
                super::space::mach_port_deallocate(space::TASK_SELF, name);
            }
            Pending::Memory { moved, .. } => {
                if let Some(name) = moved {
                    space::mach_port_deallocate(space::TASK_SELF, name);
                }
            }
            Pending::Fileport { moved, .. } => {
                if let Some(name) = moved {
                    space::mach_port_deallocate(space::TASK_SELF, name);
                }
            }
            Pending::IOSurface { moved, .. } => {
                if let Some(name) = moved {
                    space::mach_port_deallocate(space::TASK_SELF, name);
                }
            }
            Pending::OutOfLine { .. } => {}
            Pending::Receive { moved, .. } => {
                // The kernel holds the in-flight reference until the receiver
                // takes it, so this end is done with the descriptors.
                // SAFETY: this process's own copies, already sent.
                unsafe {
                    libc::close(moved.fd);
                    if moved.senders >= 0 {
                        libc::close(moved.senders);
                    }
                    for fd in moved.queue {
                        libc::close(fd);
                    }
                    for claim in moved.claims {
                        libc::close(claim);
                    }
                }
            }
        }
    }
}

/// Turn `name`, held under `disposition`, into something that can cross.
fn export(name: Name, disposition: u32) -> Result<(Reference, Option<Pending>), i32> {
    if name == MACH_PORT_NULL {
        return Ok((Reference::NONE, None));
    }
    if name == MACH_PORT_DEAD {
        return Ok((
            Reference {
                kind: refkind::DEAD,
                ..Reference::NONE
            },
            None,
        ));
    }
    match disposition {
        MOVE_RECEIVE => {
            let (address, moved) = space::take_receive_for_message(name)?;
            Ok((
                Reference {
                    kind: refkind::RECEIVE,
                    disposition: MOVE_RECEIVE as u8,
                    fd_index: -1,
                    listener: moved.senders >= 0,
                    claims: 0,
                    complete: moved.complete,
                    queue_parts: moved.queue.len() as u8,
                    address,
                    ..Reference::NONE
                },
                Some(Pending::Receive {
                    name,
                    moved,
                    address,
                }),
            ))
        }
        MAKE_SEND | COPY_SEND | MOVE_SEND => {
            if disposition != MAKE_SEND
                && let Ok(entry) = super::entry::lookup(name)
            {
                let reference = Reference {
                    kind: refkind::MEMORY,
                    disposition: MOVE_SEND as u8,
                    address: entry.identity,
                    offset: entry.offset,
                    size: entry.size,
                    protection: entry.protection,
                    memory_flags: u32::from(entry.is_copy()) * MEMORY_IS_COPY,
                    ..Reference::NONE
                };
                return Ok((
                    reference,
                    Some(Pending::Memory {
                        entry,
                        moved: (disposition == MOVE_SEND).then_some(name),
                    }),
                ));
            }
            if disposition != MAKE_SEND
                && let Some((kind, pid, identity)) = space::task_of(name)
                    .map(|(pid, image)| (refkind::TASK, pid, image))
                    .or_else(|| {
                        space::thread_of(name).map(|(pid, tid)| (refkind::THREAD, pid, tid as u64))
                    })
            {
                let address = u64::try_from(pid).map_err(|_| MACH_SEND_INVALID_RIGHT)?;
                let held = match disposition {
                    MOVE_SEND => Pending::Moved(name),
                    _ => Pending::Copied,
                };
                return Ok((
                    Reference {
                        kind,
                        disposition: MOVE_SEND as u8,
                        address,
                        offset: identity,
                        ..Reference::NONE
                    },
                    Some(held),
                ));
            }
            if disposition != MAKE_SEND
                && let Some(fileport) = super::fileport::lookup(name)
            {
                let reference = Reference {
                    kind: refkind::FILEPORT,
                    disposition: MOVE_SEND as u8,
                    address: fileport.identity,
                    memory_flags: fileport.wire_flags(),
                    ..Reference::NONE
                };
                return Ok((
                    reference,
                    Some(Pending::Fileport {
                        fileport,
                        moved: (disposition == MOVE_SEND).then_some(name),
                    }),
                ));
            }
            if disposition != MAKE_SEND
                && let Some(port) = super::iosurface::lookup(name)
            {
                let reference = Reference {
                    kind: refkind::IOSURFACE,
                    disposition: MOVE_SEND as u8,
                    address: port.identity,
                    size: port.size,
                    ..Reference::NONE
                };
                return Ok((
                    reference,
                    Some(Pending::IOSurface {
                        port,
                        moved: (disposition == MOVE_SEND).then_some(name),
                    }),
                ));
            }
            let address = space::address_of(name).ok_or(MACH_SEND_INVALID_RIGHT)?;
            let held = match disposition {
                MOVE_SEND => Pending::Moved(name),
                _ => Pending::Copied,
            };
            Ok((
                Reference {
                    kind: refkind::SEND,
                    disposition: MOVE_SEND as u8,
                    fd_index: -1,
                    listener: false,
                    claims: 0,
                    complete: false,
                    queue_parts: 0,
                    address,
                    ..Reference::NONE
                },
                Some(held),
            ))
        }
        MAKE_SEND_ONCE | MOVE_SEND_ONCE => {
            let address = space::address_of(name).ok_or(MACH_SEND_INVALID_RIGHT)?;
            let held = match disposition {
                MOVE_SEND_ONCE => Pending::Moved(name),
                _ => Pending::Copied,
            };
            Ok((
                Reference {
                    kind: refkind::SEND,
                    disposition: MOVE_SEND_ONCE as u8,
                    fd_index: -1,
                    listener: false,
                    claims: 0,
                    complete: false,
                    queue_parts: 0,
                    address,
                    ..Reference::NONE
                },
                Some(held),
            ))
        }
        _ => Err(MACH_SEND_INVALID_TYPE),
    }
}

/// The datagram for a message: the envelope, its references, then the payload.
fn encode(
    bits: u32,
    id: i32,
    reply: &Reference,
    descriptors: &[Reference],
    array_rights: &[Reference],
    payload: &[u8],
) -> Vec<u8> {
    let mut wire_bytes = Vec::with_capacity(
        envelope::FIXED + (descriptors.len() + array_rights.len()) * REFERENCE + payload.len(),
    );
    wire_bytes.extend_from_slice(&envelope::MAGIC.to_le_bytes());
    wire_bytes.extend_from_slice(&envelope::VERSION.to_le_bytes());
    wire_bytes.extend_from_slice(&bits.to_le_bytes());
    wire_bytes.extend_from_slice(&id.to_le_bytes());
    wire_bytes.extend_from_slice(&(descriptors.len() as u32).to_le_bytes());
    wire_bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    reply.encode(&mut wire_bytes);
    for reference in descriptors.iter().chain(array_rights) {
        reference.encode(&mut wire_bytes);
    }
    wire_bytes.extend_from_slice(payload);
    wire_bytes
}

/// Queue a `MACH_NOTIFY_NO_SENDERS` message on the port at `destination`.
///
/// What a kernel would write on a port's behalf: a `mach_no_senders_notification_t`
/// - header, `NDR_record_t`, and the make-send count - arriving as a message with
/// no reply port, which is how a MIG notify server tells it from a request.
pub fn deliver_no_senders(destination: wire::Address, count: u32) {
    /// `NDR_record`: little-endian integers, ASCII characters, IEEE floats.
    const NDR: [u8; 8] = [0, 0, 0, 0, 1, 0, 0, 0];
    let mut payload = Vec::with_capacity(NDR.len() + 4);
    payload.extend_from_slice(&NDR);
    payload.extend_from_slice(&count.to_le_bytes());
    let mut bytes = encode(
        MOVE_SEND_ONCE,
        space::NOTIFY_NO_SENDERS,
        &Reference::NONE,
        &[],
        &[],
        &payload,
    );
    trailer::Snapshot::kernel().append(&mut bytes);
    // A destination that is gone has nothing left to tell.
    let _ = wire::send_with_options(destination, &bytes, &[], Some(0), true);
}

/// Put the descriptors a right travels with beside `fds`, and say where they are.
///
/// A send right carries a fresh claim on its port rather than the sender's own,
/// so the right counts as a sender while the message is in flight and after the
/// sender has let go of its copy. `claims` keeps this process's end open until
/// the send has finished.
fn attach(
    reference: &mut Reference,
    held: Option<&Pending>,
    fds: &mut Vec<std::ffi::c_int>,
    claims: &mut Vec<std::os::fd::OwnedFd>,
) {
    use std::os::fd::AsRawFd;
    match reference.kind {
        refkind::MEMORY => {
            if let Some(Pending::Memory { entry, .. }) = held {
                reference.fd_index = fds.len() as i16;
                fds.push(entry.object.fd());
            }
        }
        refkind::OUT_OF_LINE => {
            if let Some(Pending::OutOfLine { snapshot, .. }) = held {
                reference.fd_index = fds.len() as i16;
                fds.push(snapshot.fd());
            }
        }
        refkind::FILEPORT => {
            if let Some(Pending::Fileport { fileport, .. }) = held {
                reference.fd_index = fds.len() as i16;
                fds.push(fileport.fd());
            }
        }
        refkind::IOSURFACE => {
            if let Some(Pending::IOSurface { port, .. }) = held {
                reference.fd_index = fds.len() as i16;
                fds.push(port.fd());
            }
        }
        refkind::RECEIVE => {
            if let Some(Pending::Receive { moved, .. }) = held {
                reference.fd_index = fds.len() as i16;
                fds.push(moved.fd);
                fds.extend_from_slice(&moved.queue);
                if moved.senders >= 0 {
                    fds.push(moved.senders);
                }
                // As many of the port's claims as fit; the rest are closed once
                // the send is done, and the port is then no longer complete.
                let room = wire::MAX_FDS.saturating_sub(fds.len());
                let carried = moved.claims.len().min(room);
                fds.extend(&moved.claims[..carried]);
                reference.claims = carried as u16;
                reference.complete = moved.complete && carried == moved.claims.len();
            }
        }
        refkind::SEND if reference.disposition as u32 != MOVE_SEND_ONCE => {
            if let Some(claim) = wire::claim(reference.address) {
                reference.fd_index = fds.len() as i16;
                fds.push(claim.as_raw_fd());
                claims.push(claim);
            }
        }
        _ => {}
    }
}

/// Read `len` bytes of the caller's message.
///
/// # Safety
///
/// `msg` addresses at least `len` readable bytes.
unsafe fn read_message(msg: *const u8, len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    // SAFETY: the caller's message, whose length it stated in `msgh_size`.
    unsafe { core::ptr::copy_nonoverlapping(msg, bytes.as_mut_ptr(), len) };
    bytes
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn qword(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn output_descriptor_size(reference: &Reference) -> usize {
    match reference.kind {
        refkind::OUT_OF_LINE | refkind::PORT_ARRAY => OOL_DESCRIPTOR,
        _ => DESCRIPTOR,
    }
}

struct Body {
    descriptors: Vec<Reference>,
    array_rights: Vec<Reference>,
    payload_at: usize,
}

fn decode_body(bytes: &[u8], count: usize, payload_size: usize) -> Option<Body> {
    if count > MAX_RIGHTS {
        return None;
    }
    let references = |at, count| -> Option<Vec<_>> {
        (0..count)
            .map(|index| Reference::decode(bytes.get(at + index * REFERENCE..)?))
            .collect()
    };
    let descriptors = references(envelope::FIXED, count)?;
    let arrays_at = envelope::FIXED + count * REFERENCE;
    let mut array_count = 0usize;
    for descriptor in descriptors.iter().filter(|r| r.kind == refkind::PORT_ARRAY) {
        if descriptor.offset != array_count as u64 || descriptor.size > MAX_RIGHTS as u64 {
            return None;
        }
        array_count += descriptor.size as usize;
        if count + array_count > MAX_RIGHTS {
            return None;
        }
    }
    let payload_at = arrays_at + array_count * REFERENCE;
    if payload_at + payload_size > bytes.len() {
        return None;
    }
    Some(Body {
        descriptors,
        array_rights: references(arrays_at, array_count)?,
        payload_at,
    })
}

fn arrives_as(disposition: u32) -> u8 {
    match disposition {
        MAKE_SEND | COPY_SEND | MOVE_SEND => MOVE_SEND as u8,
        MAKE_SEND_ONCE | MOVE_SEND_ONCE => MOVE_SEND_ONCE as u8,
        MOVE_RECEIVE => MOVE_RECEIVE as u8,
        _ => 0,
    }
}

/// # Safety
///
/// `msg` addresses a `mach_msg_header_t` and `send_size` readable bytes.
unsafe fn send(msg: *const u8, send_size: u32, timeout: Option<u32>) -> i32 {
    let size = send_size as usize;
    if !(HEADER..=wire::MAX_MESSAGE).contains(&size) {
        return MACH_SEND_TOO_LARGE;
    }
    // SAFETY: the caller's message, of the size it stated.
    let bytes = unsafe { read_message(msg, size) };

    let bits = word(&bytes, 0);
    let remote_name = word(&bytes, 8);
    let local_name = word(&bytes, 12);
    let id = word(&bytes, 20) as i32;

    let (destination, once) = match space::destination(remote_name) {
        Ok(destination) => destination,
        Err(code) => return code,
    };

    let mut pending = Vec::new();
    let failure = |pending: Vec<Pending>, code: i32| -> i32 {
        for held in pending {
            held.restore();
        }
        code
    };

    // The reply port. Its disposition is the *local* field of `msgh_bits`, which
    // is the one a MIG routine sets to `MAKE_SEND_ONCE` so the server can answer.
    let local_disposition = (bits >> BITS_LOCAL_SHIFT) & BITS_PORTS_MASK;
    let mut fds = Vec::new();
    let mut claims = Vec::new();
    let reply = match export(local_name, local_disposition) {
        Ok((mut reference, held)) => {
            attach(&mut reference, held.as_ref(), &mut fds, &mut claims);
            pending.extend(held);
            reference
        }
        Err(code) => return failure(pending, code),
    };

    let complex = bits & BITS_COMPLEX != 0;
    let mut descriptors = Vec::new();
    let mut array_rights = Vec::new();
    let mut payload_at = HEADER;

    if complex {
        if size < HEADER + BODY {
            return failure(pending, MACH_SEND_INVALID_DATA);
        }
        let count = word(&bytes, HEADER) as usize;
        if count > MAX_RIGHTS {
            return failure(pending, MACH_SEND_TOO_LARGE);
        }
        payload_at = HEADER + BODY;
        for _ in 0..count {
            let at = payload_at;
            if size < at + DESCRIPTOR {
                return failure(pending, MACH_SEND_INVALID_DATA);
            }
            match bytes[at + DESCRIPTOR_TYPE_AT] {
                DESCRIPTOR_PORT => {
                    let name = word(&bytes, at);
                    let disposition = bytes[at + DESCRIPTOR_DISPOSITION_AT] as u32;
                    match export(name, disposition) {
                        Ok((mut reference, held)) => {
                            attach(&mut reference, held.as_ref(), &mut fds, &mut claims);
                            pending.extend(held);
                            descriptors.push(reference);
                        }
                        Err(code) => return failure(pending, code),
                    }
                    payload_at += DESCRIPTOR;
                }
                kind @ (DESCRIPTOR_OOL | DESCRIPTOR_OOL_VOLATILE) => {
                    if size < at + OOL_DESCRIPTOR {
                        return failure(pending, MACH_SEND_INVALID_DATA);
                    }
                    let address = qword(&bytes, at);
                    let deallocate = bytes[at + OOL_DEALLOCATE_AT] != 0;
                    let copy = bytes[at + OOL_COPY_AT];
                    if !matches!(copy, PHYSICAL_COPY | VIRTUAL_COPY) {
                        return failure(pending, MACH_SEND_INVALID_TYPE);
                    }
                    let length = u64::from(word(&bytes, at + OOL_SIZE_AT));
                    let (mut reference, held) = if length == 0 {
                        (
                            Reference {
                                kind: refkind::OUT_OF_LINE,
                                protection: i32::from(copy),
                                memory_flags: u32::from(kind),
                                ..Reference::NONE
                            },
                            None,
                        )
                    } else {
                        let snapshot = match super::entry::snapshot(address, length) {
                            Ok(snapshot) => snapshot,
                            Err(KERN_RESOURCE_SHORTAGE) => {
                                return failure(pending, MACH_MSG_VM_KERNEL);
                            }
                            Err(_) => return failure(pending, MACH_SEND_INVALID_MEMORY),
                        };
                        if deallocate {
                            // Copy-in consumes the source before validating later rights.
                            unsafe { super::vm::vm_deallocate(space::TASK_SELF, address, length) };
                        }
                        let reference = Reference {
                            kind: refkind::OUT_OF_LINE,
                            offset: snapshot.offset,
                            size: snapshot.size,
                            protection: i32::from(copy),
                            memory_flags: u32::from(kind),
                            ..Reference::NONE
                        };
                        (reference, Some(Pending::OutOfLine { snapshot }))
                    };
                    attach(&mut reference, held.as_ref(), &mut fds, &mut claims);
                    pending.extend(held);
                    descriptors.push(reference);
                    payload_at += OOL_DESCRIPTOR;
                }
                DESCRIPTOR_OOL_PORTS => {
                    if size < at + OOL_DESCRIPTOR {
                        return failure(pending, MACH_SEND_INVALID_DATA);
                    }
                    let address = qword(&bytes, at);
                    let array_count = word(&bytes, at + OOL_SIZE_AT) as usize;
                    if count + array_rights.len() + array_count > MAX_RIGHTS {
                        return failure(pending, MACH_SEND_TOO_LARGE);
                    }
                    let disposition = u32::from(bytes[at + DESCRIPTOR_DISPOSITION_AT]);
                    if arrives_as(disposition) == 0 {
                        return failure(pending, MACH_SEND_INVALID_TYPE);
                    }
                    let mut names = vec![0; array_count * size_of::<Name>()];
                    if !names.is_empty() && super::local::read(address, &mut names).is_err() {
                        return failure(pending, MACH_SEND_INVALID_MEMORY);
                    }
                    if !names.is_empty() && bytes[at + OOL_DEALLOCATE_AT] != 0 {
                        // The names are copied before importing their rights.
                        unsafe {
                            super::vm::vm_deallocate(space::TASK_SELF, address, names.len() as u64)
                        };
                    }
                    descriptors.push(Reference {
                        kind: refkind::PORT_ARRAY,
                        disposition: arrives_as(disposition),
                        size: array_count as u64,
                        offset: array_rights.len() as u64,
                        ..Reference::NONE
                    });
                    for name in names.chunks_exact(size_of::<Name>()) {
                        match export(word(name, 0), disposition) {
                            Ok((mut reference, held)) => {
                                attach(&mut reference, held.as_ref(), &mut fds, &mut claims);
                                pending.extend(held);
                                array_rights.push(reference);
                            }
                            Err(code) => return failure(pending, code),
                        }
                    }
                    payload_at += OOL_DESCRIPTOR;
                }
                kind => {
                    announce_unsupported_descriptor(kind);
                    return failure(pending, MACH_SEND_INVALID_TYPE);
                }
            }
        }
    }

    let mut wire_bytes = encode(
        bits,
        id,
        &reply,
        &descriptors,
        &array_rights,
        &bytes[payload_at..],
    );
    if let Some(snapshot) = trailer::Snapshot::sender() {
        snapshot.append(&mut wire_bytes);
    }

    if wire_bytes.len() > wire::MAX_MESSAGE {
        return failure(pending, MACH_SEND_TOO_LARGE);
    }
    match wire::send_with_options(destination, &wire_bytes, &fds, timeout, once) {
        Ok(()) => {
            for held in pending {
                held.commit();
            }
            // A send-once right is spent by the message that used it, and the
            // destination's own right is released when it was moved.
            if let Ok((_, once)) = space::destination(remote_name)
                && once
            {
                super::space::mach_port_deallocate(space::TASK_SELF, remote_name);
            }
            MACH_MSG_SUCCESS
        }
        Err(error) => failure(
            pending,
            send_failure(error.raw_os_error().unwrap_or(libc::ECONNREFUSED)),
        ),
    }
}

fn announce_unsupported_descriptor(kind: u8) {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!(
            "rosemary: mach_msg refused unsupported descriptor type {kind}; OOL port arrays and \
             guarded ports need their own right-transfer semantics"
        );
    }
}

/// Take the next message for `rcv_name`, and the port it actually arrived on -
/// which is a member when the caller is receiving on a port set.
fn next_message(
    rcv_name: Name,
    timeout_ms: i32,
    retain: &impl Fn(&[u8]) -> bool,
) -> Result<(Datagram, Name), i32> {
    if let Some(port) = space::receiver(rcv_name) {
        return match port.receive_filtered(timeout_ms, retain) {
            Ok(Some(message)) => Ok((message, rcv_name)),
            Ok(None) => Err(MACH_RCV_TIMED_OUT),
            Err(error) if wire::receive_owner_changed(&error) => Err(MACH_RCV_PORT_CHANGED),
            Err(_) => Err(MACH_RCV_INVALID_NAME),
        };
    }

    let Some(members) = space::members(rcv_name) else {
        return Err(MACH_RCV_INVALID_NAME);
    };
    let ports: Vec<_> = members
        .iter()
        .filter_map(|name| space::receiver(*name).map(|port| (*name, port)))
        .collect();
    if ports.is_empty() {
        return Err(MACH_RCV_INVALID_NAME);
    }
    let fds: Vec<_> = ports
        .iter()
        .flat_map(|(_, port)| [port.fd(), port.cancellation_fd()])
        .collect();
    let deadline = wire::Deadline::after(timeout_ms);
    loop {
        let Some(ready) = wire::poll_any(&fds, deadline.remaining_ms()) else {
            return Err(MACH_RCV_TIMED_OUT);
        };
        if ready % 2 != 0 {
            return Err(MACH_RCV_PORT_CHANGED);
        }
        let index = ready / 2;
        let (name, port) = &ports[index];
        match port.receive_filtered(0, retain) {
            Ok(Some(message)) => return Ok((message, *name)),
            // Another thread receiving on the same set took it first, or it
            // was refused; either way the wait goes on.
            Ok(None) => continue,
            Err(error) if wire::receive_owner_changed(&error) => {
                return Err(MACH_RCV_PORT_CHANGED);
            }
            Err(_) => return Err(MACH_RCV_INVALID_NAME),
        }
    }
}

/// # Safety
///
/// `msg` addresses `rcv_size` writable bytes.
unsafe fn receive(
    msg: *mut u8,
    rcv_size: u32,
    rcv_name: Name,
    timeout_ms: i32,
    large: bool,
    options: i32,
) -> i32 {
    // SAFETY: forwards the caller's message buffer and receive parameters.
    unsafe { receive_result_options(msg, rcv_size, rcv_name, timeout_ms, large, false, options) }
        .status
}

pub(crate) struct ReceiveResult {
    pub status: i32,
    pub message_size: u32,
    pub trailer_size: u32,
    pub port: Name,
}

impl ReceiveResult {
    fn error(status: i32) -> Self {
        Self {
            status,
            message_size: 0,
            trailer_size: 0,
            port: MACH_PORT_NULL,
        }
    }
}

enum AdoptedDescriptor {
    Port {
        name: Name,
        disposition: u8,
    },
    Ports {
        address: u64,
        names: Vec<Name>,
        disposition: u8,
    },
    OutOfLine {
        address: u64,
        size: u32,
        copy: u8,
        kind: u8,
    },
}

impl AdoptedDescriptor {
    fn rollback(self) {
        match self {
            Self::Port { name, disposition } => discard_right(name, disposition),
            Self::Ports {
                address,
                names,
                disposition,
            } => {
                for &name in &names {
                    discard_right(name, disposition);
                }
                if address != 0 {
                    unsafe {
                        super::vm::vm_deallocate(
                            space::TASK_SELF,
                            address,
                            (names.len() * size_of::<Name>()) as u64,
                        );
                    }
                }
            }
            Self::OutOfLine { address, size, .. } if address != 0 && size != 0 => unsafe {
                super::vm::vm_deallocate(space::TASK_SELF, address, u64::from(size));
            },
            Self::OutOfLine { .. } => {}
        }
    }
}

fn adopt_out_of_line(
    reference: &Reference,
    message: &mut Datagram,
) -> Result<AdoptedDescriptor, i32> {
    let kind = u8::try_from(reference.memory_flags).map_err(|_| MACH_RCV_BODY_ERROR)?;
    if !matches!(kind, DESCRIPTOR_OOL | DESCRIPTOR_OOL_VOLATILE) {
        return Err(MACH_RCV_BODY_ERROR);
    }
    let copy = u8::try_from(reference.protection).map_err(|_| MACH_RCV_BODY_ERROR)?;
    if !matches!(copy, PHYSICAL_COPY | VIRTUAL_COPY) || reference.size > u64::from(u32::MAX) {
        return Err(MACH_RCV_BODY_ERROR);
    }
    let size = reference.size as u32;
    if size == 0 {
        if reference.fd_index >= 0 || reference.offset != 0 {
            return Err(MACH_RCV_BODY_ERROR);
        }
        return Ok(AdoptedDescriptor::OutOfLine {
            address: 0,
            size,
            copy,
            kind,
        });
    }
    let index = usize::try_from(reference.fd_index).map_err(|_| MACH_RCV_BODY_ERROR)?;
    let fd = message.take_fd(index).ok_or(MACH_RCV_BODY_ERROR)?;
    let address = super::entry::map_snapshot(
        unsafe { OwnedFd::from_raw_fd(fd) },
        reference.offset,
        reference.size,
    )?;
    Ok(AdoptedDescriptor::OutOfLine {
        address,
        size,
        copy,
        kind,
    })
}

fn adopt_port_array(
    descriptor: &Reference,
    rights: &[Reference],
    message: &mut Datagram,
) -> Result<AdoptedDescriptor, i32> {
    let first = descriptor.offset as usize;
    let count = descriptor.size as usize;
    let disposition = descriptor.disposition;
    let mut names = Vec::with_capacity(count);
    let adopted = (|| {
        for reference in &rights[first..first + count] {
            if !matches!(reference.kind, refkind::NONE | refkind::DEAD)
                && reference.disposition != disposition
            {
                return Err(MACH_RCV_BODY_ERROR);
            }
            names.push(reference.adopt(message)?);
        }
        let bytes: Vec<_> = names.iter().flat_map(|name| name.to_le_bytes()).collect();
        super::ool::place(&bytes).map_err(|code| {
            MACH_RCV_BODY_ERROR
                | if code == KERN_RESOURCE_SHORTAGE {
                    MACH_MSG_VM_KERNEL
                } else {
                    MACH_MSG_VM_SPACE
                }
        })
    })();
    match adopted {
        Ok(address) => Ok(AdoptedDescriptor::Ports {
            address,
            names,
            disposition,
        }),
        Err(code) => {
            for name in names {
                discard_right(name, disposition);
            }
            Err(code)
        }
    }
}

/// Receive metadata is returned separately for the Mach-port kqueue filter.
///
/// # Safety
/// `msg` addresses `rcv_size` writable bytes, or is null when that size is zero.
pub(crate) unsafe fn receive_result(
    msg: *mut u8,
    rcv_size: u32,
    rcv_name: Name,
    timeout_ms: i32,
    large: bool,
    linear: bool,
) -> ReceiveResult {
    unsafe { receive_result_options(msg, rcv_size, rcv_name, timeout_ms, large, linear, 0) }
}

unsafe fn receive_result_options(
    msg: *mut u8,
    rcv_size: u32,
    rcv_name: Name,
    timeout_ms: i32,
    large: bool,
    linear: bool,
    options: i32,
) -> ReceiveResult {
    let trailer_size = trailer::size(options);
    let retain = |bytes: &[u8]| {
        if !large
            || bytes.len() < envelope::FIXED
            || word(bytes, 0) != envelope::MAGIC
            || word(bytes, 4) != envelope::VERSION
        {
            return false;
        }
        let count = word(bytes, 16) as usize;
        let payload = word(bytes, 20) as usize;
        let Some(decoded) = decode_body(bytes, count, payload) else {
            return false;
        };
        let descriptor_bytes = decoded
            .descriptors
            .iter()
            .map(output_descriptor_size)
            .sum::<usize>();
        let body = if count > 0 || word(bytes, 8) & BITS_COMPLEX != 0 {
            BODY + descriptor_bytes
        } else {
            0
        };
        trailer::rounded(HEADER + body + payload) + trailer_size > rcv_size as usize
    };
    let (mut message, arrived_on) = match next_message(rcv_name, timeout_ms, &retain) {
        Ok(taken) => taken,
        Err(code) => return ReceiveResult::error(code),
    };

    let bytes = &message.bytes;
    if bytes.len() < envelope::FIXED
        || word(bytes, 0) != envelope::MAGIC
        || word(bytes, 4) != envelope::VERSION
    {
        return ReceiveResult::error(MACH_RCV_BODY_ERROR);
    }
    let sender_bits = word(bytes, 8);
    let id = word(bytes, 12) as i32;
    let count = word(bytes, 16) as usize;
    let payload_len = word(bytes, 20) as usize;
    let Some(decoded) = decode_body(bytes, count, payload_len) else {
        return ReceiveResult::error(MACH_RCV_BODY_ERROR);
    };

    let complex = count > 0 || sender_bits & BITS_COMPLEX != 0;
    let descriptor_bytes = decoded
        .descriptors
        .iter()
        .map(output_descriptor_size)
        .sum::<usize>();
    let body = match complex {
        true => BODY + descriptor_bytes,
        false => 0,
    };
    let size = HEADER + body + payload_len;
    let trailer_at = trailer::rounded(size);
    let mut result = ReceiveResult {
        status: MACH_MSG_SUCCESS,
        message_size: size as u32,
        trailer_size: trailer_size as u32,
        port: arrived_on,
    };
    let snapshot = match trailer::Snapshot::parse(
        &message.bytes,
        decoded.payload_at + payload_len,
        message.peer,
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => return ReceiveResult::error(error),
    };
    let mut context = 0;
    if trailer_size >= 60 {
        unsafe { space::mach_port_get_context(space::TASK_SELF, arrived_on, &mut context) };
    }
    let output_trailer = match trailer::encode(trailer_size, snapshot, message.sequence, context) {
        Ok(trailer) => trailer,
        Err(error) => return ReceiveResult::error(error),
    };

    if trailer_at + trailer_size > rcv_size as usize {
        // Without `MACH_RCV_LARGE` the message is destroyed, which is what
        // dropping `message` does - including any rights it carried. With it,
        // the caller means to come back with a bigger buffer, so the message is
        // kept for the next receive on the same port.
        if large {
            if !linear && rcv_size as usize >= HEADER {
                // SAFETY: at least a header's worth of the caller's buffer,
                // just checked.
                unsafe { write_header(msg, 0, size as u32, MACH_PORT_NULL, arrived_on, id) };
            }
            result.trailer_size = 0;
        } else if linear {
            if (rcv_size as usize) < HEADER + trailer_size || msg.is_null() {
                return ReceiveResult::error(MACH_RCV_INVALID_DATA);
            }
            // A destructive too-small receive copies only the header and trailer.
            // SAFETY: the caller's linear buffer fits both, checked above.
            unsafe {
                let destination = match sender_bits & BITS_PORTS_MASK {
                    MOVE_SEND_ONCE | MAKE_SEND_ONCE => MOVE_SEND_ONCE,
                    _ => MOVE_SEND,
                };
                write_header(
                    msg,
                    destination << BITS_LOCAL_SHIFT,
                    HEADER as u32,
                    MACH_PORT_NULL,
                    arrived_on,
                    id,
                );
                core::ptr::copy_nonoverlapping(
                    output_trailer.as_ptr(),
                    msg.add(HEADER),
                    output_trailer.len(),
                );
            }
            result.message_size = HEADER as u32;
        }
        result.status = MACH_RCV_TOO_LARGE;
        return result;
    }
    if linear && msg.is_null() {
        return ReceiveResult::error(MACH_RCV_INVALID_DATA);
    }

    // Every right in the message enters this task's space before any of it is
    // written out, so a failure part-way cannot leave the caller holding names
    // for rights it was never told about.
    let reply = Reference::decode(&bytes[24..]).unwrap_or(Reference::NONE);
    let reply_name = match reply.adopt(&mut message) {
        Ok(name) => name,
        Err(error) => return ReceiveResult::error(error),
    };
    let mut adopted = Vec::with_capacity(count);
    for reference in &decoded.descriptors {
        let result = match reference.kind {
            refkind::OUT_OF_LINE => adopt_out_of_line(reference, &mut message),
            refkind::PORT_ARRAY => adopt_port_array(reference, &decoded.array_rights, &mut message),
            _ => reference
                .adopt(&mut message)
                .map(|name| AdoptedDescriptor::Port {
                    name,
                    disposition: reference.disposition,
                }),
        };
        match result {
            Ok(descriptor) => adopted.push(descriptor),
            Err(error) => {
                discard_right(reply_name, reply.disposition);
                for descriptor in adopted {
                    descriptor.rollback();
                }
                return ReceiveResult::error(error);
            }
        }
    }

    let destination = match sender_bits & BITS_PORTS_MASK {
        MOVE_SEND_ONCE | MAKE_SEND_ONCE => MOVE_SEND_ONCE,
        _ => MOVE_SEND,
    };
    let mut bits = (reply.disposition as u32 & BITS_PORTS_MASK) | (destination << BITS_LOCAL_SHIFT);
    if complex {
        bits |= BITS_COMPLEX;
    }

    // SAFETY: the aligned message and selected trailer fit, checked above.
    unsafe {
        write_header(msg, bits, size as u32, reply_name, arrived_on, id);
        if complex {
            write_word(msg, HEADER, count as u32);
            let mut at = HEADER + BODY;
            for descriptor in &adopted {
                match *descriptor {
                    AdoptedDescriptor::Port { name, disposition } => {
                        write_word(msg, at, name);
                        write_word(msg, at + 4, 0);
                        msg.add(at + 8).write(0);
                        msg.add(at + 9).write(0);
                        msg.add(at + DESCRIPTOR_DISPOSITION_AT).write(disposition);
                        msg.add(at + DESCRIPTOR_TYPE_AT).write(DESCRIPTOR_PORT);
                        at += DESCRIPTOR;
                    }
                    AdoptedDescriptor::Ports {
                        address,
                        ref names,
                        disposition,
                    } => {
                        msg.add(at).cast::<u64>().write_unaligned(address);
                        msg.add(at + OOL_DEALLOCATE_AT).write(1);
                        msg.add(at + OOL_COPY_AT).write(VIRTUAL_COPY);
                        msg.add(at + DESCRIPTOR_DISPOSITION_AT).write(disposition);
                        msg.add(at + DESCRIPTOR_TYPE_AT).write(DESCRIPTOR_OOL_PORTS);
                        write_word(msg, at + OOL_SIZE_AT, names.len() as u32);
                        at += OOL_DESCRIPTOR;
                    }
                    AdoptedDescriptor::OutOfLine {
                        address,
                        size,
                        copy,
                        kind,
                    } => {
                        msg.add(at).cast::<u64>().write_unaligned(address);
                        msg.add(at + OOL_DEALLOCATE_AT)
                            .write(u8::from(copy == VIRTUAL_COPY));
                        msg.add(at + OOL_COPY_AT).write(copy);
                        msg.add(at + 10).write(0);
                        msg.add(at + DESCRIPTOR_TYPE_AT).write(kind);
                        write_word(msg, at + OOL_SIZE_AT, size);
                        at += OOL_DESCRIPTOR;
                    }
                }
            }
        }
        core::ptr::copy_nonoverlapping(
            message.bytes.as_ptr().add(decoded.payload_at),
            msg.add(HEADER + body),
            payload_len,
        );
        // The trailer, which `msgh_size` does not count and `rcv_size` must.
        core::ptr::write_bytes(msg.add(size), 0, trailer_at - size);
        core::ptr::copy_nonoverlapping(
            output_trailer.as_ptr(),
            msg.add(trailer_at),
            output_trailer.len(),
        );
    }
    result
}

fn discard_right(name: Name, disposition: u8) {
    if matches!(name, MACH_PORT_NULL | MACH_PORT_DEAD) {
        return;
    }
    if disposition as u32 == MOVE_RECEIVE {
        space::destroy(name);
    } else {
        space::mach_port_deallocate(space::TASK_SELF, name);
    }
}

/// # Safety
///
/// `msg` addresses at least `at + 4` writable bytes.
unsafe fn write_word(msg: *mut u8, at: usize, value: u32) {
    // SAFETY: the caller's buffer, whose length was checked before the call.
    // Unaligned because a message is only guaranteed 4-byte aligned and the
    // trailer may land anywhere.
    unsafe { msg.add(at).cast::<u32>().write_unaligned(value) };
}

/// # Safety
///
/// `msg` addresses at least [`HEADER`] writable bytes.
unsafe fn write_header(msg: *mut u8, bits: u32, size: u32, remote: Name, local: Name, id: i32) {
    // SAFETY: the caller's buffer, at least a header long.
    unsafe {
        write_word(msg, 0, bits);
        write_word(msg, 4, size);
        write_word(msg, 8, remote);
        write_word(msg, 12, local);
        write_word(msg, 16, MACH_PORT_NULL);
        write_word(msg, 20, id as u32);
    }
}

/// `mach_msg_return_t mach_msg(mach_msg_header_t *msg, mach_msg_option_t option,
/// mach_msg_size_t send_size, mach_msg_size_t rcv_size, mach_port_name_t
/// rcv_name, mach_msg_timeout_t timeout, mach_port_name_t notify)`
///
/// A single call can do both halves, in that order, which is how every MIG
/// routine with a reply is implemented.
///
/// # Safety
///
/// `msg` addresses `send_size` readable bytes when `MACH_SEND_MSG` is set and
/// `rcv_size` writable ones when `MACH_RCV_MSG` is.
pub unsafe extern "C" fn mach_msg(
    msg: *mut c_void,
    option: i32,
    send_size: u32,
    rcv_size: u32,
    rcv_name: Name,
    timeout: u32,
    _notify: Name,
) -> i32 {
    if msg.is_null() {
        return MACH_SEND_INVALID_DATA;
    }
    let msg = msg.cast::<u8>();
    if option & SEND_MSG != 0 {
        // SAFETY: the caller's message, of the size it passed.
        let sent = unsafe {
            send(
                msg,
                send_size,
                (option & SEND_TIMEOUT != 0).then_some(timeout),
            )
        };
        if sent != MACH_MSG_SUCCESS {
            return sent;
        }
    }
    if option & RCV_MSG != 0 {
        let timeout_ms = match option & RCV_TIMEOUT != 0 {
            true => timeout.min(i32::MAX as u32) as i32,
            false => -1,
        };
        // SAFETY: the caller's buffer, of the size it passed.
        return unsafe {
            receive(
                msg,
                rcv_size,
                rcv_name,
                timeout_ms,
                option & RCV_LARGE != 0,
                option,
            )
        };
    }
    MACH_MSG_SUCCESS
}

/// # Safety
/// `msg` is a readable header and contains the message length in `msgh_size`.
pub unsafe extern "C" fn mach_msg_send(msg: *mut c_void) -> i32 {
    if msg.is_null() {
        return MACH_SEND_INVALID_DATA;
    }
    // SAFETY: the caller supplies the native header; messages need only 4-byte alignment.
    let size = unsafe { msg.cast::<u8>().add(4).cast::<u32>().read_unaligned() };
    // SAFETY: forwards the message using Apple's convenience-wrapper parameters.
    unsafe { mach_msg(msg, SEND_MSG, size, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL) }
}

/// # Safety
/// `msg` is a writable receive buffer whose header gives its size and local port.
pub unsafe extern "C" fn mach_msg_receive(msg: *mut c_void) -> i32 {
    if msg.is_null() {
        return MACH_RCV_INVALID_DATA;
    }
    // SAFETY: the caller supplies the native header and receive-buffer capacity.
    let (size, local) = unsafe {
        (
            msg.cast::<u8>().add(4).cast::<u32>().read_unaligned(),
            msg.cast::<u8>().add(12).cast::<u32>().read_unaligned(),
        )
    };
    // SAFETY: forwards the buffer using Apple's convenience-wrapper parameters.
    unsafe { mach_msg(msg, RCV_MSG, 0, size, local, 0, MACH_PORT_NULL) }
}

/// `mach_msg_return_t mach_msg_overwrite(...)` - `mach_msg` with a separate
/// buffer for the reply.
///
/// The overwrite buffer is honoured only when the caller supplies one; a null
/// `rcv_msg` means "reply into `msg`", which is plain [`mach_msg`].
///
/// # Safety
///
/// As [`mach_msg`], with `rcv_msg` addressing `rcv_limit` writable bytes when
/// it is not null.
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn mach_msg_overwrite(
    msg: *mut c_void,
    option: i32,
    send_size: u32,
    rcv_size: u32,
    rcv_name: Name,
    timeout: u32,
    notify: Name,
    rcv_msg: *mut c_void,
    rcv_limit: u32,
) -> i32 {
    if rcv_msg.is_null() {
        // SAFETY: the caller's, as documented.
        return unsafe { mach_msg(msg, option, send_size, rcv_size, rcv_name, timeout, notify) };
    }
    if option & SEND_MSG != 0 {
        // SAFETY: the caller's message, of the size it passed.
        let sent = unsafe {
            send(
                msg.cast(),
                send_size,
                (option & SEND_TIMEOUT != 0).then_some(timeout),
            )
        };
        if sent != MACH_MSG_SUCCESS {
            return sent;
        }
    }
    if option & RCV_MSG != 0 {
        let timeout_ms = match option & RCV_TIMEOUT != 0 {
            true => timeout.min(i32::MAX as u32) as i32,
            false => -1,
        };
        // SAFETY: the caller's reply buffer, of the size it passed.
        return unsafe {
            receive(
                rcv_msg.cast(),
                rcv_limit.min(rcv_size),
                rcv_name,
                timeout_ms,
                option & RCV_LARGE != 0,
                option,
            )
        };
    }
    MACH_MSG_SUCCESS
}

/// `void mach_msg_destroy(mach_msg_header_t *)`
///
/// Releases every right in a message the caller has decided not to act on. The
/// rights are already in this task's space by the time a receiver sees them, so
/// skipping this leaks a name per message - which is what turns a server loop
/// that discards unknown messages into one that runs out of names.
///
/// # Safety
///
/// `msg` addresses a received `mach_msg_header_t` and the body it describes.
pub unsafe extern "C" fn mach_msg_destroy(msg: *mut c_void) {
    if msg.is_null() {
        return;
    }
    let msg = msg.cast::<u8>();
    // SAFETY: a received message, whose header states its own size.
    let (bits, size) = unsafe {
        (
            msg.cast::<u32>().read_unaligned(),
            msg.add(4).cast::<u32>().read_unaligned() as usize,
        )
    };
    // SAFETY: as above, and the size is the message's own.
    let bytes = unsafe { read_message(msg, size.clamp(HEADER, wire::MAX_MESSAGE)) };

    let remote = word(&bytes, 8);
    if remote != MACH_PORT_NULL && remote != MACH_PORT_DEAD {
        super::space::mach_port_deallocate(space::TASK_SELF, remote);
    }
    if bits & BITS_COMPLEX == 0 || bytes.len() < HEADER + BODY {
        return;
    }
    let count = word(&bytes, HEADER) as usize;
    let mut at = HEADER + BODY;
    for _ in 0..count {
        if at + DESCRIPTOR > bytes.len() {
            return;
        }
        match bytes[at + DESCRIPTOR_TYPE_AT] {
            DESCRIPTOR_PORT => {
                let name = word(&bytes, at);
                if name != MACH_PORT_NULL && name != MACH_PORT_DEAD {
                    match bytes[at + DESCRIPTOR_DISPOSITION_AT] as u32 {
                        // A receive right that arrived is destroyed, not deallocated: it is
                        // the port itself and nobody else in this task holds it.
                        MOVE_RECEIVE => {
                            space::destroy(name);
                        }
                        _ => {
                            super::space::mach_port_deallocate(space::TASK_SELF, name);
                        }
                    }
                }
                at += DESCRIPTOR;
            }
            DESCRIPTOR_OOL_VOLATILE => at += OOL_DESCRIPTOR,
            kind @ (DESCRIPTOR_OOL | DESCRIPTOR_OOL_PORTS) => {
                if at + OOL_DESCRIPTOR > bytes.len() {
                    return;
                }
                let address = qword(&bytes, at);
                let mut size = u64::from(word(&bytes, at + OOL_SIZE_AT));
                if kind == DESCRIPTOR_OOL_PORTS {
                    size *= size_of::<Name>() as u64;
                    if address != 0 && size != 0 && size <= (MAX_RIGHTS * size_of::<Name>()) as u64
                    {
                        let mut names = vec![0; size as usize];
                        if super::local::read(address, &mut names).is_ok() {
                            let disposition = bytes[at + DESCRIPTOR_DISPOSITION_AT];
                            for name in names.chunks_exact(size_of::<Name>()) {
                                discard_right(word(name, 0), disposition);
                            }
                        }
                    }
                }
                if bytes[at + OOL_DEALLOCATE_AT] != 0 && address != 0 && size != 0 {
                    unsafe { super::vm::vm_deallocate(space::TASK_SELF, address, size) };
                }
                at += OOL_DESCRIPTOR;
            }
            _ => return,
        }
    }
}

/// `kern_return_t mach_port_peek(...)`: inspect a queued message by sequence
/// number without receiving it. Sequence zero selects the head.
///
/// # Safety
///
/// All pointer arguments must address writable storage (`*trailer_infop_cnt`
/// bytes at `trailer_infop`).
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn mach_port_peek(
    task: Name,
    name: Name,
    trailer_type: u32,
    request_seqnop: *mut u32,
    msg_sizep: *mut u32,
    msg_idp: *mut i32,
    trailer_infop: *mut u8,
    trailer_infop_cnt: *mut u32,
) -> i32 {
    if task == MACH_PORT_NULL {
        return KERN_INVALID_TASK;
    }
    if name == MACH_PORT_NULL || name == MACH_PORT_DEAD {
        return KERN_INVALID_RIGHT;
    }
    if request_seqnop.is_null()
        || msg_sizep.is_null()
        || msg_idp.is_null()
        || trailer_infop.is_null()
        || trailer_infop_cnt.is_null()
    {
        return KERN_INVALID_ARGUMENT;
    }
    let elements = (trailer_type >> 24) & 0xf;
    if elements > 3 {
        return KERN_INVALID_VALUE;
    }
    let req_size = trailer::size(trailer_type as i32);
    // SAFETY: caller's in/out trailer byte count.
    let provided_cnt = unsafe { *trailer_infop_cnt } as usize;
    if req_size > provided_cnt {
        return KERN_INVALID_VALUE;
    }
    let port = match space::translate_receive(task, name) {
        Ok(port) => port,
        Err(code) => return code,
    };
    let requested_seqno = unsafe { *request_seqnop };
    let message = match port.peek(requested_seqno) {
        Ok(Some(message)) => message,
        Ok(None) => return KERN_FAILURE,
        Err(_) => return KERN_FAILURE,
    };
    let bytes = &message.bytes;
    if bytes.len() < envelope::FIXED
        || word(bytes, 0) != envelope::MAGIC
        || word(bytes, 4) != envelope::VERSION
    {
        return KERN_FAILURE;
    }
    let sender_bits = word(bytes, 8);
    let id = word(bytes, 12) as i32;
    let count = word(bytes, 16) as usize;
    let payload_len = word(bytes, 20) as usize;
    let Some(decoded) = decode_body(bytes, count, payload_len) else {
        return KERN_FAILURE;
    };
    let complex = count > 0 || sender_bits & BITS_COMPLEX != 0;
    let descriptor_bytes = decoded
        .descriptors
        .iter()
        .map(output_descriptor_size)
        .sum::<usize>();
    let body = if complex { BODY + descriptor_bytes } else { 0 };
    let size = HEADER + body + payload_len;
    let Ok(snapshot) =
        trailer::Snapshot::parse(bytes, decoded.payload_at + payload_len, message.peer)
    else {
        return KERN_FAILURE;
    };
    let Ok(mut encoded_trailer) = trailer::encode(req_size, snapshot, message.sequence, 0) else {
        return KERN_FAILURE;
    };
    // The queued trailer still has its minimum size. MIG returns the copied
    // byte count separately and XNU updates the size field only on receive.
    encoded_trailer[4..8].copy_from_slice(&(trailer::size(0) as u32).to_le_bytes());
    // SAFETY: caller's out-parameters validated non-null and `trailer_infop`
    // validated to hold at least `req_size` bytes above.
    unsafe {
        *request_seqnop = message.sequence;
        *msg_sizep = size as u32;
        *msg_idp = id;
        core::ptr::copy_nonoverlapping(encoded_trailer.as_ptr(), trailer_infop, req_size);
        *trailer_infop_cnt = req_size as u32;
    }
    KERN_SUCCESS
}

/// The reply port MIG keeps per thread.
///
/// A MIG routine sends its request with `msgh_local_port` set to this and then
/// receives the reply on it, so it has to be a real receive right and it has to
/// be the *same* one across the two halves of one call.
mod reply {
    use super::*;

    thread_local! {
        static PORT: std::cell::Cell<Name> = const { std::cell::Cell::new(MACH_PORT_NULL) };
    }

    pub extern "C" fn mig_get_reply_port() -> Name {
        PORT.with(|port| {
            if port.get() == MACH_PORT_NULL {
                let mut fresh = MACH_PORT_NULL;
                // SAFETY: a live local for the out-parameter.
                unsafe {
                    super::super::space::mach_port_allocate(
                        space::TASK_SELF,
                        space::RIGHT_RECEIVE,
                        &mut fresh,
                    )
                };
                port.set(fresh);
            }
            port.get()
        })
    }

    /// Hand a reply port back for reuse. A no-op: it was never taken away.
    pub extern "C" fn mig_put_reply_port(_name: Name) {}

    /// Throw the thread's reply port away, which a MIG routine does after a
    /// failed call so the next one is not answered by a stale reply.
    pub extern "C" fn mig_dealloc_reply_port(_name: Name) {
        PORT.with(|port| {
            let held = port.replace(MACH_PORT_NULL);
            if held != MACH_PORT_NULL {
                space::destroy(held);
            }
        });
    }
}

pub use reply::{mig_dealloc_reply_port, mig_get_reply_port, mig_put_reply_port};

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a `mach_msg_header_t` plus `extra` bytes of payload.
    fn message(bits: u32, remote: Name, local: Name, id: i32, extra: &[u8]) -> Vec<u8> {
        let size = HEADER + extra.len();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&bits.to_le_bytes());
        bytes.extend_from_slice(&(size as u32).to_le_bytes());
        bytes.extend_from_slice(&remote.to_le_bytes());
        bytes.extend_from_slice(&local.to_le_bytes());
        bytes.extend_from_slice(&MACH_PORT_NULL.to_le_bytes());
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(extra);
        bytes
    }

    fn allocate_receive() -> Name {
        let mut name = MACH_PORT_NULL;
        // SAFETY: a live local for the out-parameter.
        unsafe {
            super::super::space::mach_port_allocate(
                space::TASK_SELF,
                space::RIGHT_RECEIVE,
                &mut name,
            )
        };
        name
    }

    #[test]
    fn a_message_sent_to_a_port_comes_back_with_its_id_and_payload() {
        let port = allocate_receive();
        let mut sent = message(0, port, MACH_PORT_NULL, 0x1234, b"eight!!\0");
        // SAFETY: `sent` is a whole message of the size in its header.
        let rc = unsafe {
            mach_msg(
                sent.as_mut_ptr().cast(),
                SEND_MSG,
                sent.len() as u32,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);

        let mut buf = vec![0u8; 256];
        // SAFETY: 256 writable bytes for the reply.
        let rc = unsafe {
            mach_msg(
                buf.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                buf.len() as u32,
                port,
                1000,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);
        assert_eq!(word(&buf, 20) as i32, 0x1234, "msgh_id");
        assert_eq!(
            word(&buf, 4) as usize,
            HEADER + 8,
            "msgh_size excludes the trailer"
        );
        assert_eq!(
            word(&buf, 12),
            port,
            "msgh_local_port is the port it arrived on"
        );
        assert_eq!(&buf[HEADER..HEADER + 8], b"eight!!\0");
        // The trailer the kernel appends, which `msgh_size` does not count.
        assert_eq!(word(&buf, HEADER + 8 + 4) as usize, TRAILER);

        space::destroy(port);
    }

    #[test]
    fn convenience_calls_use_the_header_size_and_receive_port() {
        let port = allocate_receive();
        let mut sent = message(
            MAKE_SEND_ONCE,
            port,
            MACH_PORT_NULL,
            4321,
            &[11, 22, 33, 44],
        );
        let declared_size = sent.len();
        sent.extend_from_slice(&[0xa5; 64]);
        assert_eq!(
            unsafe { mach_msg_send(sent.as_mut_ptr().cast()) },
            MACH_MSG_SUCCESS
        );
        let mut received = [0xcc; 40];
        unsafe {
            write_header(
                received.as_mut_ptr(),
                0,
                received.len() as u32,
                MACH_PORT_NULL,
                port,
                0,
            )
        };
        assert_eq!(
            unsafe { mach_msg_receive(received.as_mut_ptr().cast()) },
            MACH_MSG_SUCCESS
        );
        assert_eq!(word(&received, 4) as usize, declared_size);
        assert_eq!(word(&received, 12), port);
        assert_eq!(word(&received, 20), 4321);
        assert_eq!(
            (word(&received, 0) >> BITS_LOCAL_SHIFT) & BITS_PORTS_MASK,
            MOVE_SEND_ONCE
        );
        assert_eq!(&received[HEADER..HEADER + 4], &[11, 22, 33, 44]);
        assert_eq!(
            &received[declared_size..declared_size + TRAILER],
            &[0, 0, 0, 0, 8, 0, 0, 0]
        );
        space::destroy(port);
    }

    #[test]
    fn a_receive_with_no_message_times_out_rather_than_waiting() {
        let port = allocate_receive();
        let mut buf = vec![0u8; 64];
        // SAFETY: 64 writable bytes.
        let rc = unsafe {
            mach_msg(
                buf.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                buf.len() as u32,
                port,
                20,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_RCV_TIMED_OUT);
        space::destroy(port);
    }

    fn wait_until_receive_is_held(name: Name) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let probe = space::receiver(name).expect("receive right");
            let held = Arc::strong_count(&probe) >= 3;
            drop(probe);
            if held {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "receiver did not enter its wait"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn moving_a_right_wakes_a_direct_receive_with_port_changed() {
        let port = allocate_receive();
        let waiter = std::thread::spawn(move || next_message(port, -1, &|_| false));
        wait_until_receive_is_held(port);

        let moved = space::move_receive(port).expect("move receive");
        match waiter.join().expect("waiter") {
            Err(error) => assert_eq!(error, MACH_RCV_PORT_CHANGED),
            Ok(_) => panic!("the old receive unexpectedly got a message"),
        }

        let moved = space::insert_receive(moved);
        space::destroy(moved);
    }

    #[test]
    fn moving_a_port_set_member_wakes_the_set_with_port_changed() {
        let port = allocate_receive();
        let mut set = MACH_PORT_NULL;
        // SAFETY: a live local for the output name.
        assert_eq!(
            unsafe { space::mach_port_allocate(space::TASK_SELF, space::RIGHT_PORT_SET, &mut set) },
            KERN_SUCCESS
        );
        assert_eq!(
            space::mach_port_insert_member(space::TASK_SELF, port, set),
            KERN_SUCCESS
        );
        let waiter = std::thread::spawn(move || next_message(set, -1, &|_| false));
        wait_until_receive_is_held(port);

        let moved = space::move_receive(port).expect("move receive");
        match waiter.join().expect("waiter") {
            Err(error) => assert_eq!(error, MACH_RCV_PORT_CHANGED),
            Ok(_) => panic!("the old port-set receive unexpectedly got a message"),
        }

        let moved = space::insert_receive(moved);
        space::destroy(set);
        space::destroy(moved);
    }

    #[test]
    fn failed_move_receive_send_restores_the_same_name() {
        let destination = allocate_receive();
        space::receiver(destination)
            .expect("destination")
            .set_queue_limit(0)
            .expect("zero limit");
        let carried = allocate_receive();
        let carried_address = space::address_of(carried);

        let mut descriptor = Vec::new();
        descriptor.extend_from_slice(&1u32.to_le_bytes());
        descriptor.extend_from_slice(&carried.to_le_bytes());
        descriptor.extend_from_slice(&0u32.to_le_bytes());
        descriptor.extend_from_slice(&[0, 0, MOVE_RECEIVE as u8, DESCRIPTOR_PORT]);
        let mut sent = message(BITS_COMPLEX, destination, MACH_PORT_NULL, 91, &descriptor);
        // SAFETY: a complete message and an immediate send deadline.
        assert_eq!(
            unsafe {
                mach_msg(
                    sent.as_mut_ptr().cast(),
                    SEND_MSG | SEND_TIMEOUT,
                    sent.len() as u32,
                    0,
                    MACH_PORT_NULL,
                    0,
                    MACH_PORT_NULL,
                )
            },
            MACH_SEND_TIMED_OUT
        );
        assert_eq!(space::address_of(carried), carried_address);
        assert!(
            space::receiver(carried).is_some(),
            "the failed send restored the original receive name"
        );

        space::destroy(carried);
        space::destroy(destination);
    }

    /// The reply port is how a MIG routine gets an answer, so the send right
    /// the sender put in `msgh_local_port` has to arrive as a usable name.
    #[test]
    fn a_reply_port_arrives_as_a_send_right_that_can_be_answered() {
        let service = allocate_receive();
        let reply = allocate_receive();
        let bits = MAKE_SEND_ONCE << BITS_LOCAL_SHIFT;
        let mut sent = message(bits, service, reply, 99, &[]);
        // SAFETY: a whole message of the size in its header.
        let rc = unsafe {
            mach_msg(
                sent.as_mut_ptr().cast(),
                SEND_MSG,
                sent.len() as u32,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);

        let mut buf = vec![0u8; 256];
        // SAFETY: 256 writable bytes.
        unsafe {
            mach_msg(
                buf.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                buf.len() as u32,
                service,
                1000,
                MACH_PORT_NULL,
            )
        };
        let answer_to = word(&buf, 8);
        assert_ne!(answer_to, MACH_PORT_NULL);
        assert_eq!(word(&buf, 0) & BITS_PORTS_MASK, MOVE_SEND_ONCE);
        assert_eq!(space::address_of(answer_to), space::address_of(reply));

        // And the answer reaches the port that asked for it.
        let mut back = message(0, answer_to, MACH_PORT_NULL, 100, &[]);
        // SAFETY: a whole message of the size in its header.
        let rc = unsafe {
            mach_msg(
                back.as_mut_ptr().cast(),
                SEND_MSG,
                back.len() as u32,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);
        // SAFETY: 256 writable bytes.
        let rc = unsafe {
            mach_msg(
                buf.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                buf.len() as u32,
                reply,
                1000,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);
        assert_eq!(word(&buf, 20) as i32, 100);

        space::destroy(service);
        space::destroy(reply);
    }

    /// A right inside a message: the shape of Crashpad's handshake, minus the
    /// process boundary.
    #[test]
    fn a_port_descriptor_carries_a_right_that_the_receiver_can_use() {
        let service = allocate_receive();
        let carried = allocate_receive();
        let address = space::address_of(carried).unwrap();

        let mut descriptor = Vec::new();
        descriptor.extend_from_slice(&1u32.to_le_bytes()); // one descriptor
        descriptor.extend_from_slice(&carried.to_le_bytes());
        descriptor.extend_from_slice(&0u32.to_le_bytes());
        descriptor.extend_from_slice(&[0, 0, MOVE_RECEIVE as u8, DESCRIPTOR_PORT]);
        descriptor.extend_from_slice(&0xdead_beefu32.to_le_bytes()); // the payload

        let mut sent = message(BITS_COMPLEX, service, MACH_PORT_NULL, 7, &descriptor);
        // SAFETY: a whole message of the size in its header.
        let rc = unsafe {
            mach_msg(
                sent.as_mut_ptr().cast(),
                SEND_MSG,
                sent.len() as u32,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);
        assert!(
            space::receiver(carried).is_none(),
            "a moved receive right leaves the sender's space"
        );

        let mut buf = vec![0u8; 256];
        // SAFETY: 256 writable bytes.
        let rc = unsafe {
            mach_msg(
                buf.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                buf.len() as u32,
                service,
                1000,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);
        assert_ne!(word(&buf, 0) & BITS_COMPLEX, 0, "still complex");
        assert_eq!(word(&buf, HEADER), 1, "one descriptor");
        let arrived = word(&buf, HEADER + BODY);
        assert_eq!(
            buf[HEADER + BODY + DESCRIPTOR_DISPOSITION_AT] as u32,
            MOVE_RECEIVE
        );
        assert_eq!(space::address_of(arrived), Some(address));
        assert!(
            space::receiver(arrived).is_some(),
            "and it is a receive right"
        );
        assert_eq!(
            word(&buf, HEADER + BODY + DESCRIPTOR),
            0xdead_beef,
            "the payload follows the descriptors"
        );

        space::destroy(service);
        space::destroy(arrived);
    }

    #[test]
    fn a_moved_task_send_right_keeps_its_process_identity() {
        const PID: i32 = 0x3fff_0000;
        const IMAGE: u64 = 0x1234_5678_9abc_def0;
        let service = allocate_receive();
        let task = space::insert_task(PID, IMAGE);
        assert_eq!(space::task_of(task), Some((PID, IMAGE)));

        let mut descriptor = Vec::new();
        descriptor.extend_from_slice(&1u32.to_le_bytes());
        descriptor.extend_from_slice(&task.to_le_bytes());
        descriptor.extend_from_slice(&0u32.to_le_bytes());
        descriptor.extend_from_slice(&[0, 0, MOVE_SEND as u8, DESCRIPTOR_PORT]);
        let mut sent = message(
            BITS_COMPLEX,
            service,
            MACH_PORT_NULL,
            0x4d4f_4a4f,
            &descriptor,
        );
        assert_eq!(
            unsafe {
                mach_msg(
                    sent.as_mut_ptr().cast(),
                    SEND_MSG,
                    sent.len() as u32,
                    0,
                    MACH_PORT_NULL,
                    0,
                    MACH_PORT_NULL,
                )
            },
            MACH_MSG_SUCCESS
        );
        assert_eq!(space::task_of(task), None, "the sender moved its right");

        let mut received = vec![0_u8; 128];
        assert_eq!(
            unsafe {
                mach_msg(
                    received.as_mut_ptr().cast(),
                    RCV_MSG | RCV_TIMEOUT,
                    0,
                    received.len() as u32,
                    service,
                    1000,
                    MACH_PORT_NULL,
                )
            },
            MACH_MSG_SUCCESS
        );
        let at = HEADER + BODY;
        let arrived = word(&received, at);
        assert_eq!(received[at + DESCRIPTOR_DISPOSITION_AT], MOVE_SEND as u8);
        assert_eq!(received[at + DESCRIPTOR_TYPE_AT], DESCRIPTOR_PORT);
        assert_eq!(space::task_of(arrived), Some((PID, IMAGE)));

        unsafe { mach_msg_destroy(received.as_mut_ptr().cast()) };
        assert_eq!(space::task_of(arrived), None);
        space::destroy(service);
    }

    #[test]
    fn virtual_ool_memory_is_a_misaligned_receiver_owned_snapshot() {
        let page = super::super::info::page_size();
        let mut source = 0;
        assert_eq!(
            unsafe {
                super::super::vm::vm_allocate(
                    space::TASK_SELF,
                    &mut source,
                    page * 2,
                    super::super::local::VM_FLAGS_ANYWHERE,
                )
            },
            KERN_SUCCESS
        );
        let address = source + page / 2;
        let size = 0x1508_u32;
        let expected = (0..size).map(|index| index as u8).collect::<Vec<_>>();
        unsafe { super::super::local::write(address, &expected) }.unwrap();

        let port = allocate_receive();
        let mut descriptor = Vec::new();
        descriptor.extend_from_slice(&1u32.to_le_bytes());
        descriptor.extend_from_slice(&address.to_le_bytes());
        descriptor.extend_from_slice(&[0, VIRTUAL_COPY, 0, DESCRIPTOR_OOL]);
        descriptor.extend_from_slice(&size.to_le_bytes());
        let mut sent = message(BITS_COMPLEX, port, MACH_PORT_NULL, 1, &descriptor);
        assert_eq!(
            unsafe {
                mach_msg(
                    sent.as_mut_ptr().cast(),
                    SEND_MSG,
                    sent.len() as u32,
                    0,
                    MACH_PORT_NULL,
                    0,
                    MACH_PORT_NULL,
                )
            },
            MACH_MSG_SUCCESS
        );

        unsafe { super::super::local::write(address, b"changed") }.unwrap();
        let mut received = vec![0_u8; 256];
        assert_eq!(
            unsafe {
                mach_msg(
                    received.as_mut_ptr().cast(),
                    RCV_MSG | RCV_TIMEOUT,
                    0,
                    received.len() as u32,
                    port,
                    1000,
                    MACH_PORT_NULL,
                )
            },
            MACH_MSG_SUCCESS
        );
        let at = HEADER + BODY;
        let copied = qword(&received, at);
        assert_eq!(copied & (page - 1), address & (page - 1));
        assert_eq!(received[at + OOL_DEALLOCATE_AT], 1);
        assert_eq!(received[at + OOL_COPY_AT], VIRTUAL_COPY);
        assert_eq!(received[at + DESCRIPTOR_TYPE_AT], DESCRIPTOR_OOL);
        assert_eq!(word(&received, at + OOL_SIZE_AT), size);
        let mut actual = vec![0; size as usize];
        super::super::local::read(copied, &mut actual).unwrap();
        assert_eq!(actual, expected);

        unsafe { mach_msg_destroy(received.as_mut_ptr().cast()) };
        assert!(super::super::local::read(copied, &mut [0]).is_err());
        assert_eq!(
            unsafe { super::super::vm::vm_deallocate(space::TASK_SELF, source, page * 2) },
            KERN_SUCCESS
        );
        space::destroy(port);
    }

    #[test]
    fn successful_ool_deallocate_consumes_the_sender_mapping() {
        let page = super::super::info::page_size();
        let mut source = 0;
        assert_eq!(
            unsafe {
                super::super::vm::vm_allocate(
                    space::TASK_SELF,
                    &mut source,
                    page,
                    super::super::local::VM_FLAGS_ANYWHERE,
                )
            },
            KERN_SUCCESS
        );
        unsafe { super::super::local::write(source, b"owned") }.unwrap();
        let port = allocate_receive();
        let mut descriptor = Vec::new();
        descriptor.extend_from_slice(&1u32.to_le_bytes());
        descriptor.extend_from_slice(&source.to_le_bytes());
        descriptor.extend_from_slice(&[1, VIRTUAL_COPY, 0, DESCRIPTOR_OOL]);
        descriptor.extend_from_slice(&5u32.to_le_bytes());
        let mut sent = message(BITS_COMPLEX, port, MACH_PORT_NULL, 2, &descriptor);
        assert_eq!(
            unsafe {
                mach_msg(
                    sent.as_mut_ptr().cast(),
                    SEND_MSG,
                    sent.len() as u32,
                    0,
                    MACH_PORT_NULL,
                    0,
                    MACH_PORT_NULL,
                )
            },
            MACH_MSG_SUCCESS
        );
        assert!(super::super::local::read(source, &mut [0]).is_err());
        let mut received = vec![0_u8; 128];
        assert_eq!(
            unsafe {
                mach_msg(
                    received.as_mut_ptr().cast(),
                    RCV_MSG | RCV_TIMEOUT,
                    0,
                    received.len() as u32,
                    port,
                    1000,
                    MACH_PORT_NULL,
                )
            },
            MACH_MSG_SUCCESS
        );
        let copied = qword(&received, HEADER + BODY);
        let mut actual = [0; 5];
        super::super::local::read(copied, &mut actual).unwrap();
        assert_eq!(&actual, b"owned");
        unsafe { mach_msg_destroy(received.as_mut_ptr().cast()) };
        space::destroy(port);
    }

    #[test]
    fn failed_send_still_consumes_an_ool_source_marked_for_deallocation() {
        let page = super::super::info::page_size();
        let mut source = 0;
        assert_eq!(
            unsafe {
                super::super::vm::vm_allocate(
                    space::TASK_SELF,
                    &mut source,
                    page,
                    super::super::local::VM_FLAGS_ANYWHERE,
                )
            },
            KERN_SUCCESS
        );
        unsafe { super::super::local::write(source, b"kept") }.unwrap();
        let port = allocate_receive();
        let mut descriptors = Vec::new();
        descriptors.extend_from_slice(&2u32.to_le_bytes());
        descriptors.extend_from_slice(&source.to_le_bytes());
        descriptors.extend_from_slice(&[1, VIRTUAL_COPY, 0, DESCRIPTOR_OOL]);
        descriptors.extend_from_slice(&4u32.to_le_bytes());
        descriptors.extend_from_slice(&0xdead_beefu32.to_le_bytes());
        descriptors.extend_from_slice(&0u32.to_le_bytes());
        descriptors.extend_from_slice(&[0, 0, COPY_SEND as u8, DESCRIPTOR_PORT]);
        let mut sent = message(BITS_COMPLEX, port, MACH_PORT_NULL, 3, &descriptors);
        assert_eq!(
            unsafe {
                mach_msg(
                    sent.as_mut_ptr().cast(),
                    SEND_MSG,
                    sent.len() as u32,
                    0,
                    MACH_PORT_NULL,
                    0,
                    MACH_PORT_NULL,
                )
            },
            MACH_SEND_INVALID_RIGHT
        );
        assert!(super::super::local::read(source, &mut [0]).is_err());
        space::destroy(port);
    }

    #[test]
    fn a_send_to_a_name_that_is_not_a_right_fails_rather_than_going_nowhere() {
        let mut sent = message(0, 0x7fff_0000, MACH_PORT_NULL, 1, &[]);
        // SAFETY: a whole message of the size in its header.
        let rc = unsafe {
            mach_msg(
                sent.as_mut_ptr().cast(),
                SEND_MSG,
                sent.len() as u32,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_SEND_INVALID_DEST);
    }

    /// Too small a buffer destroys the message unless the caller said it would
    /// come back, in which case the message waits for the bigger buffer.
    #[test]
    fn a_message_too_large_for_the_buffer_is_kept_only_when_the_caller_asked() {
        let port = allocate_receive();
        let payload = [0u8; 64];
        let mut sent = message(0, port, MACH_PORT_NULL, 5, &payload);
        let send_once = |bytes: &mut Vec<u8>| {
            // SAFETY: a whole message of the size in its header.
            unsafe {
                mach_msg(
                    bytes.as_mut_ptr().cast(),
                    SEND_MSG,
                    bytes.len() as u32,
                    0,
                    MACH_PORT_NULL,
                    0,
                    MACH_PORT_NULL,
                )
            }
        };
        assert_eq!(send_once(&mut sent), MACH_MSG_SUCCESS);

        let mut small = vec![0u8; HEADER + 8];
        // SAFETY: `small.len()` writable bytes.
        let rc = unsafe {
            mach_msg(
                small.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT | RCV_LARGE,
                0,
                small.len() as u32,
                port,
                100,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_RCV_TOO_LARGE);
        assert_eq!(
            word(&small, 4) as usize,
            HEADER + payload.len(),
            "the size the caller needs"
        );

        let mut big = vec![0u8; 256];
        // SAFETY: 256 writable bytes.
        let rc = unsafe {
            mach_msg(
                big.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                big.len() as u32,
                port,
                100,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS, "the held message was still there");
        assert_eq!(word(&big, 20) as i32, 5);

        // Without `MACH_RCV_LARGE` the message goes away instead.
        assert_eq!(send_once(&mut sent), MACH_MSG_SUCCESS);
        // SAFETY: `small.len()` writable bytes.
        let rc = unsafe {
            mach_msg(
                small.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                small.len() as u32,
                port,
                100,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_RCV_TOO_LARGE);
        // SAFETY: 256 writable bytes.
        let rc = unsafe {
            mach_msg(
                big.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                big.len() as u32,
                port,
                50,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_RCV_TIMED_OUT, "it was destroyed, not queued");

        space::destroy(port);
    }

    /// A port set has no queue of its own: a receive on one answers with a
    /// message from a member, and says which member it came from.
    #[test]
    fn a_receive_on_a_port_set_names_the_member_it_arrived_on() {
        let mut set = MACH_PORT_NULL;
        // SAFETY: a live local for the out-parameter.
        unsafe {
            super::super::space::mach_port_allocate(
                space::TASK_SELF,
                space::RIGHT_PORT_SET,
                &mut set,
            )
        };
        let first = allocate_receive();
        let second = allocate_receive();
        super::super::space::mach_port_insert_member(space::TASK_SELF, first, set);
        super::super::space::mach_port_insert_member(space::TASK_SELF, second, set);

        let mut sent = message(0, second, MACH_PORT_NULL, 42, &[]);
        // SAFETY: a whole message of the size in its header.
        unsafe {
            mach_msg(
                sent.as_mut_ptr().cast(),
                SEND_MSG,
                sent.len() as u32,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            )
        };

        let mut buf = vec![0u8; 256];
        // SAFETY: 256 writable bytes.
        let rc = unsafe {
            mach_msg(
                buf.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                buf.len() as u32,
                set,
                1000,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);
        assert_eq!(word(&buf, 20) as i32, 42);
        assert_eq!(word(&buf, 12), second, "the member, not the set");

        space::destroy(set);
        space::destroy(first);
        space::destroy(second);
    }

    #[test]
    fn a_migs_reply_port_is_one_per_thread_and_survives_until_it_is_thrown_away() {
        let first = mig_get_reply_port();
        assert_ne!(first, MACH_PORT_NULL);
        assert_eq!(mig_get_reply_port(), first);
        mig_dealloc_reply_port(first);
        let second = mig_get_reply_port();
        assert_ne!(second, first);

        let other = std::thread::spawn(|| mig_get_reply_port()).join().unwrap();
        assert_ne!(other, second, "a reply port belongs to one thread");
        mig_dealloc_reply_port(second);
    }

    /// Receive one message from `port` into a fresh buffer, or `None` on timeout.
    fn out_of_line(kind: u8, address: u64, size: u32, flags: [u8; 3]) -> Vec<u8> {
        let mut bytes = address.to_le_bytes().to_vec();
        bytes.extend_from_slice(&[flags[0], flags[1], flags[2], kind]);
        bytes.extend_from_slice(&size.to_le_bytes());
        bytes
    }

    fn send_complex(port: Name, descriptors: &[Vec<u8>], payload: &[u8]) -> i32 {
        let mut body = (descriptors.len() as u32).to_le_bytes().to_vec();
        for descriptor in descriptors {
            body.extend_from_slice(descriptor);
        }
        body.extend_from_slice(payload);
        let mut sent = message(BITS_COMPLEX, port, MACH_PORT_NULL, 3, &body);
        // SAFETY: a whole message of the size in its header.
        unsafe {
            mach_msg(
                sent.as_mut_ptr().cast(),
                SEND_MSG,
                sent.len() as u32,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            )
        }
    }

    /// Each name in a port array crosses as its own right, and the array
    /// arrives in pages of the receiver's own.
    #[test]
    fn an_out_of_line_port_array_carries_each_right() {
        let port = allocate_receive();
        let first = allocate_receive();
        let second = allocate_receive();
        let names = [first, MACH_PORT_NULL, second];
        let descriptor = out_of_line(
            DESCRIPTOR_OOL_PORTS,
            names.as_ptr() as u64,
            names.len() as u32,
            [0, PHYSICAL_COPY, MAKE_SEND as u8],
        );
        assert_eq!(send_complex(port, &[descriptor], &[]), MACH_MSG_SUCCESS);

        let arrived = take(port, 1000).expect("the message");
        let at = HEADER + BODY;
        assert_eq!(arrived[at + DESCRIPTOR_TYPE_AT], DESCRIPTOR_OOL_PORTS);
        assert_eq!(
            u32::from(arrived[at + DESCRIPTOR_DISPOSITION_AT]),
            MOVE_SEND
        );
        assert_eq!(word(&arrived, at + OOL_SIZE_AT), 3);
        let array = qword(&arrived, at);
        assert_ne!(array, names.as_ptr() as u64);
        // SAFETY: the three names the receive placed at `array`.
        let received = unsafe { std::slice::from_raw_parts(array as *const Name, 3) };
        assert_eq!(space::address_of(received[0]), space::address_of(first));
        assert_eq!(received[1], MACH_PORT_NULL);
        assert_eq!(space::address_of(received[2]), space::address_of(second));

        // SAFETY: the message just received, in its own buffer.
        unsafe { mach_msg_destroy(arrived.as_ptr().cast_mut().cast()) };
        assert!(
            !starnix::memory::mapped(array as usize),
            "destroying the message frees the array"
        );
        space::destroy(port);
        space::destroy(first);
        space::destroy(second);
    }

    fn take(port: Name, timeout_ms: u32) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; 256];
        // SAFETY: 256 writable bytes.
        let rc = unsafe {
            mach_msg(
                buf.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                buf.len() as u32,
                port,
                timeout_ms,
                MACH_PORT_NULL,
            )
        };
        (rc == MACH_MSG_SUCCESS).then_some(buf)
    }

    fn request_no_senders(port: Name, notify: Name) {
        // SAFETY: a null `previous` is allowed.
        let rc = unsafe {
            space::mach_port_request_notification(
                space::TASK_SELF,
                port,
                space::NOTIFY_NO_SENDERS,
                0,
                notify,
                MAKE_SEND_ONCE,
                core::ptr::null_mut(),
            )
        };
        assert_eq!(rc, KERN_SUCCESS);
    }

    #[test]
    fn the_last_send_right_going_away_is_reported_to_the_notify_port() {
        let port = allocate_receive();
        let notify = allocate_receive();
        let first = space::insert_send(space::address_of(port).unwrap());
        let second = space::insert_send(space::address_of(port).unwrap());
        assert_eq!(first, second, "one name for one port");
        request_no_senders(port, notify);

        assert!(take(notify, 200).is_none(), "a sender is still held");
        space::mach_port_deallocate(space::TASK_SELF, first);
        assert!(take(notify, 200).is_none(), "one of two references remains");
        space::mach_port_deallocate(space::TASK_SELF, first);

        let told = take(notify, 2000).expect("a no-senders notification");
        assert_eq!(word(&told, 20) as i32, 0o106, "MACH_NOTIFY_NO_SENDERS");
        assert_eq!(
            word(&told, 4) as usize,
            HEADER + 8 + 4,
            "a notification's size"
        );
        assert_eq!(word(&told, 12), notify, "it arrived on the notify port");
        assert_eq!(word(&told, 8), MACH_PORT_NULL, "and has nobody to reply to");
        assert_eq!(word(&told, HEADER + 8), 1, "one right was ever made");

        space::destroy(port);
        space::destroy(notify);
    }

    /// A right inside a queued message is a sender, which is what keeps a port
    /// that was just handed to a client from being declared abandoned before the
    /// client has looked at the message.
    #[test]
    fn a_send_right_in_flight_still_counts_as_a_sender() {
        let port = allocate_receive();
        let notify = allocate_receive();
        let mailbox = allocate_receive();
        let held = space::insert_send(space::address_of(port).unwrap());
        request_no_senders(port, notify);

        let mut descriptor = Vec::new();
        descriptor.extend_from_slice(&1u32.to_le_bytes());
        descriptor.extend_from_slice(&held.to_le_bytes());
        descriptor.extend_from_slice(&0u32.to_le_bytes());
        descriptor.extend_from_slice(&[0, 0, MOVE_SEND as u8, DESCRIPTOR_PORT]);
        let mut sent = message(BITS_COMPLEX, mailbox, MACH_PORT_NULL, 9, &descriptor);
        // SAFETY: a whole message of the size in its header.
        let rc = unsafe {
            mach_msg(
                sent.as_mut_ptr().cast(),
                SEND_MSG,
                sent.len() as u32,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);
        let mut send_refs = 1;
        assert_eq!(
            unsafe {
                space::mach_port_get_refs(space::TASK_SELF, held, space::RIGHT_SEND, &mut send_refs)
            },
            KERN_SUCCESS
        );
        assert_eq!(send_refs, 0, "the sender gave its send right away");
        assert!(space::receiver(port).is_some(), "its receive right remains");
        assert!(
            take(notify, 300).is_none(),
            "the right is in the mailbox, not gone"
        );

        let arrived = take(mailbox, 1000).expect("the message");
        let received = word(&arrived, HEADER + BODY);
        assert_eq!(
            space::address_of(received),
            space::address_of(port),
            "it names the same port"
        );
        assert!(take(notify, 300).is_none(), "now the receiver holds it");

        space::mach_port_deallocate(space::TASK_SELF, received);
        assert!(take(notify, 2000).is_some(), "and now nobody does");

        space::destroy(port);
        space::destroy(notify);
        space::destroy(mailbox);
    }

    /// The case this exists for: the holder of the right is another process, and
    /// it exiting is the only thing that releases it.
    #[test]
    fn a_holder_process_that_exits_is_reported_as_no_senders() {
        let port = allocate_receive();
        let notify = allocate_receive();
        let address = space::address_of(port).unwrap();
        request_no_senders(port, notify);

        let claim = wire::claim(address).expect("a claim");
        // SAFETY: the child calls only async-signal-safe functions and never
        // returns into the test harness.
        let child = unsafe { libc::fork() };
        if child == 0 {
            unsafe {
                libc::usleep(300_000);
                libc::_exit(0);
            }
        }
        assert!(child > 0, "fork");
        // The child's copy is the only one left.
        drop(claim);
        assert!(take(notify, 100).is_none(), "the child still holds it");
        let mut status = 0;
        // SAFETY: the child just forked, and a live local for the status.
        unsafe { libc::waitpid(child, &mut status, 0) };
        assert!(take(notify, 2000).is_some(), "the holder is gone");

        space::destroy(port);
        space::destroy(notify);
    }

    /// How a crash reporter hands over its exception port: the client creates it,
    /// keeps a send right, and moves the receive right to its handler - which
    /// then asks to be told when the client's right is gone.
    #[test]
    fn a_moved_receive_right_keeps_the_senders_it_already_had() {
        let port = allocate_receive();
        let notify = allocate_receive();
        let mailbox = allocate_receive();
        let address = space::address_of(port).unwrap();
        let held = space::insert_send(address);

        let mut descriptor = Vec::new();
        descriptor.extend_from_slice(&1u32.to_le_bytes());
        descriptor.extend_from_slice(&port.to_le_bytes());
        descriptor.extend_from_slice(&0u32.to_le_bytes());
        descriptor.extend_from_slice(&[0, 0, MOVE_RECEIVE as u8, DESCRIPTOR_PORT]);
        let mut sent = message(BITS_COMPLEX, mailbox, MACH_PORT_NULL, 11, &descriptor);
        // SAFETY: a whole message of the size in its header.
        let rc = unsafe {
            mach_msg(
                sent.as_mut_ptr().cast(),
                SEND_MSG,
                sent.len() as u32,
                0,
                MACH_PORT_NULL,
                0,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);
        let arrived = take(mailbox, 1000).expect("the message");
        let moved = word(&arrived, HEADER + BODY);
        assert!(space::receiver(moved).is_some(), "a receive right again");

        request_no_senders(moved, notify);
        assert!(
            take(notify, 300).is_none(),
            "the sender's right is still held"
        );
        space::mach_port_deallocate(space::TASK_SELF, held);
        assert!(take(notify, 2000).is_some(), "and then it is not");

        space::destroy(moved);
        space::destroy(notify);
        space::destroy(mailbox);
    }

    /// A crash reporter registers its handler's port and lets go of its own
    /// right at once, because the kernel keeps one.
    #[test]
    fn a_registered_exception_port_is_a_sender_until_it_is_replaced() {
        const MASK: u32 = 1 << 9;
        let port = allocate_receive();
        let notify = allocate_receive();
        let held = space::insert_send(space::address_of(port).unwrap());
        super::super::task::task_set_exception_ports(space::TASK_SELF, MASK, held, 1, 0);
        request_no_senders(port, notify);

        space::mach_port_deallocate(space::TASK_SELF, held);
        assert!(
            take(notify, 300).is_none(),
            "the registration holds the port"
        );
        super::super::task::task_set_exception_ports(space::TASK_SELF, MASK, MACH_PORT_NULL, 0, 0);
        assert!(take(notify, 2000).is_some(), "until it is cleared");

        space::destroy(port);
        space::destroy(notify);
    }

    #[test]
    fn mach_port_peek_reports_empty_and_queued_messages_without_consuming() {
        let port = allocate_receive();
        let sender = space::insert_send(space::address_of(port).unwrap());

        let mut seqno = 0u32;
        let mut msg_size = 0u32;
        let mut msg_id = 0i32;
        let mut trailer = [0u8; 68];
        let mut trailer_cnt = 4u32;

        // Buffer smaller than minimum 8-byte trailer -> KERN_INVALID_VALUE (18).
        let kr = unsafe {
            mach_port_peek(
                space::TASK_SELF,
                port,
                0,
                &mut seqno,
                &mut msg_size,
                &mut msg_id,
                trailer.as_mut_ptr(),
                &mut trailer_cnt,
            )
        };
        assert_eq!(kr, KERN_INVALID_VALUE);

        // Empty port -> KERN_FAILURE (5), matching XNU + Chromium WaitableEvent::PeekPort.
        trailer_cnt = trailer.len() as u32;
        let kr = unsafe {
            mach_port_peek(
                space::TASK_SELF,
                port,
                0,
                &mut seqno,
                &mut msg_size,
                &mut msg_id,
                trailer.as_mut_ptr(),
                &mut trailer_cnt,
            )
        };
        assert_eq!(kr, KERN_FAILURE);
        assert_eq!(trailer_cnt, trailer.len() as u32);

        // The port has two pending 32-byte messages.
        let mut outgoing = vec![0u8; 32];
        for id in [0x1234, 0x1235] {
            unsafe {
                write_header(
                    outgoing.as_mut_ptr(),
                    COPY_SEND,
                    32,
                    sender,
                    MACH_PORT_NULL,
                    id,
                );
                assert_eq!(
                    mach_msg(
                        outgoing.as_mut_ptr().cast(),
                        SEND_MSG,
                        32,
                        0,
                        MACH_PORT_NULL,
                        0,
                        MACH_PORT_NULL,
                    ),
                    MACH_MSG_SUCCESS,
                );
            }
        }

        // An explicit sequence past the head can be inspected first.
        for (requested, expected_id) in [(1, 0x1235), (0, 0x1234), (0, 0x1234)] {
            seqno = requested;
            msg_size = 0;
            msg_id = 0;
            trailer_cnt = 12;
            let kr = unsafe {
                mach_port_peek(
                    space::TASK_SELF,
                    port,
                    1 << 24,
                    &mut seqno,
                    &mut msg_size,
                    &mut msg_id,
                    trailer.as_mut_ptr(),
                    &mut trailer_cnt,
                )
            };
            assert_eq!(kr, KERN_SUCCESS);
            assert_eq!(msg_size, 32);
            assert_eq!(seqno, requested);
            assert_eq!(msg_id, expected_id);
            assert_eq!(trailer_cnt, 12);
            assert_eq!(word(&trailer, 4), TRAILER as u32);
            assert_eq!(word(&trailer, 8), requested);
        }

        for expected_id in [0x1234, 0x1235] {
            assert_eq!(word(&take(port, 1000).unwrap(), 20), expected_id);
        }

        // Queue is empty again -> KERN_FAILURE (5).
        seqno = 0;
        trailer_cnt = 8;
        let kr = unsafe {
            mach_port_peek(
                space::TASK_SELF,
                port,
                0,
                &mut seqno,
                &mut msg_size,
                &mut msg_id,
                trailer.as_mut_ptr(),
                &mut trailer_cnt,
            )
        };
        assert_eq!(kr, KERN_FAILURE);

        space::mach_port_deallocate(space::TASK_SELF, sender);
        space::destroy(port);
    }
}
