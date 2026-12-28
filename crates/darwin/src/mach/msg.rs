use libc::os::error::ErrorExt;
use libc::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ffi::c_void;

use super::handoff;
use super::kern::*;
use super::local;
use super::ool;
use super::space::{self, MACH_PORT_DEAD, MACH_PORT_NULL, Name};
use super::wire::{self, Arrival, Datagram, MAX_RIGHTS, Receiver};

/// `MACH_MSG_TYPE_*`, the dispositions a header field or descriptor can carry.
pub const MOVE_RECEIVE: u32 = 16;
pub const MOVE_SEND: u32 = 17;
pub const MOVE_SEND_ONCE: u32 = 18;
pub const COPY_SEND: u32 = 19;
pub const MAKE_SEND: u32 = 20;
pub const MAKE_SEND_ONCE: u32 = 21;

/// `MACH_MSGH_BITS_*`.
pub(super) const BITS_COMPLEX: u32 = 0x8000_0000;
pub const BITS_PORTS_MASK: u32 = 0x1f;
pub const BITS_LOCAL_SHIFT: u32 = 8;

/// `MACH_SEND_MSG` and friends, from `<mach/message.h>`.
pub const SEND_MSG: i32 = 0x0000_0001;
pub const RCV_MSG: i32 = 0x0000_0002;
pub const RCV_LARGE: i32 = 0x0000_0004;
pub const SEND_TIMEOUT: i32 = 0x0000_0010;
pub const RCV_TIMEOUT: i32 = 0x0000_0100;

/// `MACH_MSG_*_DESCRIPTOR`, and where a 64-bit descriptor's fields sit.
///
/// The type byte is at offset 11 of *every* descriptor, whatever its kind and
/// whatever its length - the headers lay the bitfields out that way on purpose,
/// so a reader can tell what it is looking at before it knows how far to step.
pub(super) mod descriptor {
    pub const PORT: u8 = 0;
    pub const OOL: u8 = 1;
    pub const OOL_PORTS: u8 = 2;
    /// Copied exactly as `OOL` is; only `mach_msg_destroy` tells them apart.
    pub const OOL_VOLATILE: u8 = 3;

    pub const DEALLOCATE_AT: usize = 8;
    pub const COPY_AT: usize = 9;
    /// A port's, or a port array's, disposition.
    pub const DISPOSITION_AT: usize = 10;
    pub const TYPE_AT: usize = 11;
    /// An out-of-line region's size, or a port array's count.
    pub const SIZE_AT: usize = 12;

    /// `mach_msg_port_descriptor_t`.
    pub const PORT_LEN: usize = 12;
    /// `mach_msg_ool_descriptor64_t` and `mach_msg_ool_ports_descriptor64_t`.
    pub const OOL_LEN: usize = 16;
}

/// `MACH_MSG_PHYSICAL_COPY` and `MACH_MSG_VIRTUAL_COPY`, the only copy options
/// a sender may give out-of-line memory.
const PHYSICAL_COPY: u8 = 0;
const VIRTUAL_COPY: u8 = 1;

/// `mach_msg_header_t` and `mach_msg_body_t`, in bytes. Both are the same size
/// on x86-64 and arm64.
pub(super) const HEADER: usize = 24;
pub(super) const BODY: usize = 4;

/// `mach_msg_trailer_t`: the eight bytes the kernel appends to a received
/// message. `msgh_size` does not include it, but `rcv_size` has to - which is
/// the arithmetic a receiver gets wrong and then blames on the sender.
const TRAILER: usize = 8;
/// `MACH_MSG_TRAILER_FORMAT_0`.
const TRAILER_FORMAT_0: u32 = 0;

/// `MACH_RCV_TRAILER_ELEMENTS(option)`: how much trailer a receiver asks for.
const TRAILER_ELEMENTS_SHIFT: u32 = 24;
const TRAILER_ELEMENTS_MASK: i32 = 0xf;

/// The trailers `<mach/message.h>` defines, by `MACH_RCV_TRAILER_*` element
/// count, and the size `REQUESTED_TRAILER_SIZE` gives each.
mod trailer {
    pub const SEQNO: u32 = 1;
    pub const SENDER: u32 = 2;
    pub const AUDIT: u32 = 3;
    pub const SIZES: [usize; 8] = [8, 12, 20, 52, 60, 64, 68, 68];
    /// Offsets of `msgh_seqno`, `msgh_sender` and `msgh_audit`.
    pub const SEQNO_AT: usize = 8;
    pub const SENDER_AT: usize = 12;
    pub const AUDIT_AT: usize = 20;
}

/// `KERNEL_AUDIT_TOKEN_VALUE`.
const KERNEL_AUDIT_TOKEN: [u32; 8] = [0; 8];

/// What a trailer says about a message's sender: its `audit_token_t`.
///
/// The host pid is the kernel's word, through the socket; who that process is
/// as a guest - its ids - is the process server's.
fn audit_token(sender: Option<i32>) -> [u32; 8] {
    let Some(host) = sender else {
        return [0; 8];
    };
    let pid = crate::process::guest_pid(host);
    let ids = match host == crate::process::host_self() {
        true => {
            let me = crate::credentials::current();
            Some((me.ruid, me.euid, me.rgid, me.egid))
        }
        false => {
            let _host = crate::syscall::ScopedHostSyscallContext::new();
            server::client::process(host).map(|p| (p.uid, p.euid, p.gid, p.egid))
        }
    };
    let Some((uid, euid, gid, egid)) = ids else {
        // FIXME (ACCURACY): a sender the process server does not know has no
        // ids to report, so only its pid is told.
        return [0, 0, 0, 0, 0, pid as u32, 0, 0];
    };
    // `audit_token_to_au32`'s order: auid, euid, egid, ruid, rgid, pid, asid,
    // pidversion. FIXME (ACCURACY): no audit sessions or pid versions are
    // kept, so auid, asid and pidversion read zero.
    [0, euid, egid, uid, gid, pid as u32, 0, 0]
}

/// The envelope that crosses the socket, in front of the message's own bytes:
/// the fixed part, a [`Record`] per descriptor, every right the descriptors
/// carry as a [`Reference`], then the payload.
mod envelope {
    pub const MAGIC: u32 = 0x3372_4d43;
    pub const VERSION: u32 = 4;
    /// Offsets in the fixed part.
    pub const BITS_AT: usize = 8;
    pub const ID_AT: usize = 12;
    pub const RECORDS_AT: usize = 16;
    pub const REFERENCES_AT: usize = 20;
    pub const PAYLOAD_AT: usize = 24;
    /// Which of the datagram's descriptors is the out-of-line memory object,
    /// and how many bytes of it the message uses.
    pub const MEMORY_FD_AT: usize = 28;
    pub const MEMORY_LEN_AT: usize = 32;
    /// Where in the memory object the payload is, or [`INLINE`] for one that
    /// follows the references in the datagram.
    pub const SPILL_AT: usize = 40;
    pub const INLINE: u64 = u64::MAX;
    pub const REPLY_AT: usize = 48;
    /// Beside the message's own bits: this is a notification, which a kernel
    /// sends itself and not on behalf of the task it is about.
    pub const FROM_KERNEL: u32 = 0x0080_0000;
    pub const FIXED: usize = REPLY_AT + super::REFERENCE;
}

/// The largest message a task may send, not counting out-of-line memory: XNU's
/// `IPC_KMSG_MAX_SPACE`. What a datagram cannot hold travels in the message's
/// memory object.
const MAX_INLINE: usize = 64 * 1024 * 1024;

/// A port reference as it crosses: 24 bytes, never a name.
const REFERENCE: usize = 24;

/// A descriptor as it crosses: its type, the disposition and copy option the
/// receiver sees, a count, and where its contents are - the index of its first
/// [`Reference`] for a port or a port array, its offset in the memory object for
/// out-of-line memory.
#[derive(Clone, Copy)]
struct Record {
    kind: u8,
    disposition: u8,
    copy: u8,
    /// One for a port, the names in a port array, the bytes of a region.
    count: u32,
    at: u64,
}

const RECORD: usize = 16;

impl Record {
    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&[self.kind, self.disposition, self.copy, 0]);
        out.extend_from_slice(&self.count.to_le_bytes());
        out.extend_from_slice(&self.at.to_le_bytes());
    }

    fn decode(bytes: &[u8]) -> Option<Record> {
        let bytes: &[u8; RECORD] = bytes.get(..RECORD)?.try_into().ok()?;
        Some(Record {
            kind: bytes[0],
            disposition: bytes[1],
            copy: bytes[2],
            count: word(bytes, 4),
            at: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
        })
    }

    /// The length of the descriptor the receiver is given for this.
    fn received_len(&self) -> usize {
        match self.kind {
            descriptor::PORT => descriptor::PORT_LEN,
            _ => descriptor::OOL_LEN,
        }
    }

    /// Whether this stays within the `references` and `memory` bytes that
    /// came with it.
    fn fits(&self, references: usize, memory: u64) -> bool {
        let end = self.at.checked_add(u64::from(self.count));
        match self.kind {
            descriptor::PORT => self.count == 1 && end.is_some_and(|end| end <= references as u64),
            descriptor::OOL_PORTS => end.is_some_and(|end| end <= references as u64),
            descriptor::OOL | descriptor::OOL_VOLATILE => end.is_some_and(|end| end <= memory),
            _ => false,
        }
    }
}

/// A descriptor as it sits in a message, sent or received.
#[derive(Clone, Copy)]
enum Descriptor {
    Port {
        name: Name,
        disposition: u32,
    },
    Memory {
        address: u64,
        size: u32,
        copy: u8,
        deallocate: bool,
        volatile: bool,
    },
    Ports {
        address: u64,
        count: u32,
        disposition: u32,
        deallocate: bool,
    },
}

impl Descriptor {
    /// The descriptor at `at` in `bytes`, and its length.
    ///
    /// `MACH_SEND_INVALID_TYPE` for a kind this transport does not carry, and
    /// `MACH_SEND_INVALID_DATA` for one that runs past the message.
    fn parse(bytes: &[u8], at: usize) -> Result<(Descriptor, usize), i32> {
        let kind = *bytes
            .get(at + descriptor::TYPE_AT)
            .ok_or(MACH_SEND_INVALID_DATA)?;
        let len = match kind {
            descriptor::PORT => descriptor::PORT_LEN,
            descriptor::OOL | descriptor::OOL_PORTS | descriptor::OOL_VOLATILE => {
                descriptor::OOL_LEN
            }
            _ => {
                announce_unsupported(kind);
                return Err(MACH_SEND_INVALID_TYPE);
            }
        };
        let field = bytes.get(at..at + len).ok_or(MACH_SEND_INVALID_DATA)?;
        let disposition = u32::from(field[descriptor::DISPOSITION_AT]);
        if kind == descriptor::PORT {
            let name = word(field, 0);
            return Ok((Descriptor::Port { name, disposition }, len));
        }
        let address = u64::from_le_bytes(field[..8].try_into().unwrap());
        let size = word(field, descriptor::SIZE_AT);
        let deallocate = field[descriptor::DEALLOCATE_AT] != 0;
        let parsed = match kind {
            descriptor::OOL_PORTS => Descriptor::Ports {
                address,
                count: size,
                disposition,
                deallocate,
            },
            _ => Descriptor::Memory {
                address,
                size,
                copy: field[descriptor::COPY_AT],
                deallocate,
                volatile: kind == descriptor::OOL_VOLATILE,
            },
        };
        Ok((parsed, len))
    }

    /// Append this descriptor as a receiver is given it.
    ///
    /// A port array always arrives in pages of its own that the receiver is
    /// told to deallocate; memory is to be deallocated when it was a virtual
    /// copy, which is what `ipc_kmsg_deflate_memory_descriptor` says too.
    fn write(&self, out: &mut Vec<u8>) {
        match *self {
            Descriptor::Port { name, disposition } => {
                out.extend_from_slice(&name.to_le_bytes());
                out.extend_from_slice(&[0; 6]);
                out.extend_from_slice(&[disposition as u8, descriptor::PORT]);
            }
            Descriptor::Memory {
                address,
                size,
                copy,
                volatile,
                ..
            } => {
                let kind = match volatile {
                    true => descriptor::OOL_VOLATILE,
                    false => descriptor::OOL,
                };
                out.extend_from_slice(&address.to_le_bytes());
                out.extend_from_slice(&[u8::from(copy == VIRTUAL_COPY), copy, 0, kind]);
                out.extend_from_slice(&size.to_le_bytes());
            }
            Descriptor::Ports {
                address,
                count,
                disposition,
                ..
            } => {
                out.extend_from_slice(&address.to_le_bytes());
                out.extend_from_slice(&[1, VIRTUAL_COPY, disposition as u8, descriptor::OOL_PORTS]);
                out.extend_from_slice(&count.to_le_bytes());
            }
        }
    }
}

/// The disposition a right sent under `disposition` arrives with, as
/// `ipc_object_copyin_type` answers it: zero for one that names no right.
fn arrives_as(disposition: u32) -> u32 {
    match disposition {
        MOVE_RECEIVE => MOVE_RECEIVE,
        MOVE_SEND | COPY_SEND | MAKE_SEND => MOVE_SEND,
        MOVE_SEND_ONCE | MAKE_SEND_ONCE => MOVE_SEND_ONCE,
        _ => 0,
    }
}

/// What a [`Reference`] refers to.
mod refkind {
    pub const NONE: u8 = 0;
    /// A send capability: the receiver may send to `address`.
    pub const SEND: u8 = 1;
    /// A receive right, whose socket is the descriptor at `fd_index`.
    pub const RECEIVE: u8 = 2;
    /// A right whose port is gone.
    pub const DEAD: u8 = 3;
    /// A send right to a task: its guest pid in `peer`, its image in `address`.
    pub const TASK: u8 = 4;
    /// A send right to a thread: its host pid in `peer`, its tid in `address`.
    pub const THREAD: u8 = 5;
    /// A send right to a memory entry: its object is the descriptor at
    /// `fd_index`, its window `size` bytes from `address`.
    pub const MEMORY: u8 = 6;
    /// A send right to an open file, from `fileport_makeport`: the descriptor
    /// at `fd_index`.
    pub const FILE: u8 = 7;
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
    address: u64,
    /// The process a task or thread right belongs to, carried where a port
    /// right's descriptor bookkeeping would be.
    peer: i32,
    /// A memory entry's window length, its `VM_PROT_*` limit and whether it
    /// was made as a copy; the protection and flag ride in the bookkeeping
    /// word too.
    size: u64,
    protection: i32,
    is_copy: bool,
}

impl Reference {
    const NONE: Reference = Reference {
        kind: refkind::NONE,
        disposition: 0,
        fd_index: -1,
        listener: false,
        claims: 0,
        complete: false,
        address: 0,
        peer: 0,
        size: 0,
        protection: 0,
        is_copy: false,
    };

    fn names_a_process(&self) -> bool {
        matches!(self.kind, refkind::TASK | refkind::THREAD)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.kind);
        out.push(self.disposition);
        out.extend_from_slice(&self.fd_index.to_le_bytes());
        let extra = match self.names_a_process() {
            true => self.peer as u32,
            false if self.kind == refkind::MEMORY => {
                self.protection as u32 | u32::from(self.is_copy) << 16
            }
            false => {
                u32::from(self.claims)
                    | u32::from(self.listener) << 16
                    | u32::from(self.complete) << 17
            }
        };
        out.extend_from_slice(&extra.to_le_bytes());
        out.extend_from_slice(&self.address.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
    }

    fn decode(bytes: &[u8]) -> Option<Reference> {
        let bytes: &[u8; REFERENCE] = bytes.get(..REFERENCE)?.try_into().ok()?;
        let extra = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        let decoded = Reference {
            kind: bytes[0],
            disposition: bytes[1],
            fd_index: i16::from_le_bytes([bytes[2], bytes[3]]),
            listener: extra & 1 << 16 != 0,
            claims: (extra & 0xffff) as u16,
            complete: extra & 1 << 17 != 0,
            address: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
            peer: 0,
            size: u64::from_le_bytes(bytes[16..24].try_into().ok()?),
            protection: 0,
            is_copy: false,
        };
        let bare = Reference {
            listener: false,
            claims: 0,
            complete: false,
            ..decoded
        };
        Some(match decoded.kind {
            _ if decoded.names_a_process() => Reference {
                peer: extra as i32,
                ..bare
            },
            refkind::MEMORY => Reference {
                protection: (extra & 0xffff) as i32,
                is_copy: extra & 1 << 16 != 0,
                ..bare
            },
            _ => decoded,
        })
    }

    /// Put this reference into the receiving task's space and answer with the
    /// name it got.
    fn adopt(&self, message: &mut Datagram) -> Name {
        match self.kind {
            refkind::SEND => match self.disposition as u32 {
                MOVE_SEND_ONCE => space::insert_send_once(self.address),
                _ => {
                    let claim = usize::try_from(self.fd_index)
                        .ok()
                        .and_then(|index| message.take_fd(index))
                        // SAFETY: a descriptor that arrived over `SCM_RIGHTS`,
                        // now owned by this process.
                        .map(|fd| unsafe { libc::os::fd::OwnedFd::from_raw_fd(fd) });
                    space::insert_send_with(self.address, claim)
                }
            },
            refkind::RECEIVE => match message.take_fd(self.fd_index.max(0) as usize) {
                Some(fd) => {
                    let base = self.fd_index.max(0) as usize;
                    let senders = match self.listener {
                        true => message.take_fd(base + 1).unwrap_or(-1),
                        false => -1,
                    };
                    let claims: Vec<_> = (0..self.claims as usize)
                        .filter_map(|i| message.take_fd(base + 2 + i))
                        .collect();
                    let complete = self.complete && claims.len() == self.claims as usize;
                    // SAFETY: descriptors that arrived over `SCM_RIGHTS` for
                    // the socket bound to `address`, its listener and the
                    // claims on it, now owned by this process.
                    space::insert_receive(unsafe {
                        Receiver::adopt(fd, senders, claims, complete, self.address)
                    })
                }
                // The sender said a right was coming and none did. The name it
                // would have had is dead rather than null, so a caller that
                // sends to it is told the port is gone.
                None => MACH_PORT_DEAD,
            },
            refkind::DEAD => MACH_PORT_DEAD,
            refkind::TASK => space::insert_task(self.peer, self.address),
            refkind::THREAD => space::insert_thread(self.peer, self.address as i32),
            refkind::MEMORY => match usize::try_from(self.fd_index)
                .ok()
                .and_then(|index| message.take_fd(index))
            {
                // SAFETY: a descriptor that arrived over `SCM_RIGHTS`, now
                // owned by this process.
                Some(fd) => super::entry::adopt(
                    unsafe { libc::os::fd::OwnedFd::from_raw_fd(fd) },
                    self.address,
                    self.size,
                    self.protection,
                    self.is_copy,
                ),
                None => MACH_PORT_DEAD,
            },
            refkind::FILE => match usize::try_from(self.fd_index)
                .ok()
                .and_then(|index| message.take_fd(index))
            {
                // SAFETY: a descriptor that arrived over `SCM_RIGHTS`, now
                // owned by this process.
                Some(fd) => super::fileport::insert(unsafe { OwnedFd::from_raw_fd(fd) }),
                None => MACH_PORT_DEAD,
            },
            _ => MACH_PORT_NULL,
        }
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
    /// Out-of-line memory, or a port array, the sender asked to give up.
    Deallocate { address: u64, size: u64 },
    /// A memory entry, kept alive while its object's descriptor is in flight,
    /// and the name to release once it is away when the right was moved.
    Memory {
        entry: std::sync::Arc<super::entry::Entry>,
        moved: Option<Name>,
    },
    /// The same for an open file.
    File {
        file: std::sync::Arc<OwnedFd>,
        moved: Option<Name>,
    },
}

impl Pending {
    /// The send failed: put back whatever was taken.
    fn restore(self) {
        match self {
            Pending::Copied
            | Pending::Moved(_)
            | Pending::Deallocate { .. }
            | Pending::Memory { .. }
            | Pending::File { .. } => {}
            Pending::Receive {
                name,
                moved,
                address,
            } => {
                // SAFETY: the descriptors taken out of the space above, never
                // handed to anything else.
                let port = unsafe {
                    Receiver::adopt(
                        moved.fd,
                        moved.senders,
                        moved.claims,
                        moved.complete,
                        address,
                    )
                };
                space::restore_receive(name, port);
            }
        }
    }

    /// The send succeeded: consume what the disposition said it would.
    fn commit(self) {
        match self {
            Pending::Copied
            | Pending::Memory { moved: None, .. }
            | Pending::File { moved: None, .. } => {}
            Pending::Moved(name)
            | Pending::Memory {
                moved: Some(name), ..
            }
            | Pending::File {
                moved: Some(name), ..
            } => {
                super::space::mach_port_deallocate(space::TASK_SELF, name);
            }
            // Where the host keeps in-flight descriptors safe, the message's
            // reference is enough; elsewhere `send` hands these to `handoff`.
            Pending::Receive { moved, .. } => moved.close(),
            Pending::Deallocate { address, size } => {
                // SAFETY: memory the sender said it was done with once sent.
                unsafe { super::vm::vm_deallocate(space::TASK_SELF, address, size) };
            }
        }
    }
}

/// Whether `name` holds a right to a real port, which crosses by its address.
fn is_port(name: Name) -> bool {
    space::address_of(name).is_some()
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
    if matches!(disposition, COPY_SEND | MOVE_SEND)
        && let Ok(entry) = super::entry::lookup(name)
    {
        return Ok((
            Reference {
                kind: refkind::MEMORY,
                disposition: MOVE_SEND as u8,
                address: entry.offset,
                size: entry.size,
                protection: entry.protection,
                is_copy: entry.is_copy(),
                ..Reference::NONE
            },
            Some(Pending::Memory {
                entry,
                moved: (disposition == MOVE_SEND).then_some(name),
            }),
        ));
    }
    if matches!(disposition, COPY_SEND | MOVE_SEND)
        && let Some(file) = super::fileport::lookup(name)
    {
        return Ok((
            Reference {
                kind: refkind::FILE,
                disposition: MOVE_SEND as u8,
                ..Reference::NONE
            },
            Some(Pending::File {
                file,
                moved: (disposition == MOVE_SEND).then_some(name),
            }),
        ));
    }
    match disposition {
        MOVE_RECEIVE => {
            let port = space::move_receive(name)?;
            let address = port.address();
            let moved = port.into_parts();
            Ok((
                Reference {
                    kind: refkind::RECEIVE,
                    disposition: MOVE_RECEIVE as u8,
                    fd_index: -1,
                    listener: moved.senders >= 0,
                    claims: 0,
                    complete: moved.complete,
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
        // `MAKE_SEND` needs a receive right, which no task or thread has.
        COPY_SEND | MOVE_SEND if !is_port(name) => {
            // A task or thread is no port with an address: it crosses as the
            // process and the thread it names.
            let (kind, peer, address) = match space::task_of(name) {
                Some((pid, image)) => (refkind::TASK, pid, image),
                None => {
                    let (pid, tid) = space::thread_of(name).ok_or(MACH_SEND_INVALID_RIGHT)?;
                    (refkind::THREAD, pid, tid as u64)
                }
            };
            let held = match disposition {
                MOVE_SEND => Pending::Moved(name),
                _ => Pending::Copied,
            };
            Ok((
                Reference {
                    kind,
                    disposition: MOVE_SEND as u8,
                    address,
                    peer,
                    ..Reference::NONE
                },
                Some(held),
            ))
        }
        MAKE_SEND | COPY_SEND | MOVE_SEND => {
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
                    address,
                    ..Reference::NONE
                },
                Some(held),
            ))
        }
        _ => Err(MACH_SEND_INVALID_TYPE),
    }
}

/// What a message carries besides its payload, ready to cross.
struct Carried {
    reply: Reference,
    records: Vec<Record>,
    references: Vec<Reference>,
    /// The memory object's index among the datagram's descriptors, and how many
    /// of its bytes the message uses.
    memory: Option<(usize, u64)>,
    /// Where in the memory object the payload is, and its length, when the
    /// datagram had no room for it.
    spilled: Option<(u64, usize)>,
}

impl Carried {
    const NOTHING: Carried = Carried {
        reply: Reference::NONE,
        records: Vec::new(),
        references: Vec::new(),
        memory: None,
        spilled: None,
    };
}

/// The datagram for a message: the envelope, then the payload unless it was
/// spilled.
fn encode(bits: u32, id: i32, carried: &Carried, payload: &[u8]) -> Vec<u8> {
    let (memory_fd, memory_len) = match carried.memory {
        Some((index, len)) => (index as i32, len),
        None => (-1, 0),
    };
    let (spill, payload_len) = carried.spilled.unwrap_or((envelope::INLINE, payload.len()));
    let mut wire_bytes = Vec::with_capacity(
        envelope::FIXED
            + carried.records.len() * RECORD
            + carried.references.len() * REFERENCE
            + payload.len(),
    );
    wire_bytes.extend_from_slice(&envelope::MAGIC.to_le_bytes());
    wire_bytes.extend_from_slice(&envelope::VERSION.to_le_bytes());
    wire_bytes.extend_from_slice(&bits.to_le_bytes());
    wire_bytes.extend_from_slice(&id.to_le_bytes());
    wire_bytes.extend_from_slice(&(carried.records.len() as u32).to_le_bytes());
    wire_bytes.extend_from_slice(&(carried.references.len() as u32).to_le_bytes());
    wire_bytes.extend_from_slice(&(payload_len as u32).to_le_bytes());
    wire_bytes.extend_from_slice(&memory_fd.to_le_bytes());
    wire_bytes.extend_from_slice(&memory_len.to_le_bytes());
    wire_bytes.extend_from_slice(&spill.to_le_bytes());
    carried.reply.encode(&mut wire_bytes);
    for record in &carried.records {
        record.encode(&mut wire_bytes);
    }
    for reference in &carried.references {
        reference.encode(&mut wire_bytes);
    }
    wire_bytes.extend_from_slice(payload);
    wire_bytes
}

/// Queue a `<mach/notify.h>` message on the port at `destination`.
///
/// What a kernel would write on a port's behalf: a header, an `NDR_record_t` and
/// one word - the make-send count, or the name the message is about - arriving
/// with no reply port, which is how a MIG notify server tells it from a request.
pub fn deliver_notification(destination: wire::Address, id: i32, word: u32) {
    /// `NDR_record`: little-endian integers, ASCII characters, IEEE floats.
    const NDR: [u8; 8] = [0, 0, 0, 0, 1, 0, 0, 0];
    let mut payload = Vec::with_capacity(NDR.len() + 4);
    payload.extend_from_slice(&NDR);
    payload.extend_from_slice(&word.to_le_bytes());
    let bits = MOVE_SEND_ONCE | envelope::FROM_KERNEL;
    let bytes = encode(bits, id, &Carried::NOTHING, &payload);
    // A destination that is gone has nothing left to tell.
    let _ = wire::send(destination, &bytes, &[]);
}

/// Queue a message of nothing but its header, with `id`, on the port at
/// `destination`, as `notifyd` does.
pub fn deliver_empty(destination: wire::Address, id: i32) {
    let bytes = encode(MOVE_SEND, id, &Carried::NOTHING, &[]);
    // A destination that is gone has nothing left to tell.
    let _ = wire::send(destination, &bytes, &[]);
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
    claims: &mut Vec<libc::os::fd::OwnedFd>,
) {
    use libc::os::fd::AsRawFd;
    match reference.kind {
        refkind::RECEIVE => {
            if let Some(Pending::Receive { moved, .. }) = held {
                reference.fd_index = fds.len() as i16;
                fds.push(moved.fd);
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
        refkind::MEMORY => {
            if let Some(Pending::Memory { entry, .. }) = held {
                reference.fd_index = fds.len() as i16;
                fds.push(entry.object.fd());
            }
        }
        refkind::FILE => {
            if let Some(Pending::File { file, .. }) = held {
                reference.fd_index = fds.len() as i16;
                fds.push(file.as_raw_fd());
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

/// What [`send`] answers for a destination with no room for the message now,
/// which is no `mach_msg_return_t`: the caller waits for room instead.
const QUEUE_FULL: i32 = -1;

/// [`send`], waiting for room at the destination as long as the caller would.
///
/// Linux waits in the send itself when there is no timeout. XNU's datagram
/// sockets refuse at once and have nothing to wait on.
///
/// A send that gives up has already taken the message in, so its rights and
/// memory are handed back through the buffer ([`pseudo_receive`]).
///
/// # Safety
///
/// As [`send`], and `msg` is writable.
unsafe fn send_waiting(msg: *mut u8, send_size: u32, option: i32, timeout: u32) -> i32 {
    const POLL: std::time::Duration = std::time::Duration::from_millis(1);
    let deadline = wire::Deadline::after(match option & SEND_TIMEOUT != 0 {
        true => timeout.min(i32::MAX as u32) as i32,
        false => -1,
    });
    let full = match option & SEND_TIMEOUT != 0 {
        true => wire::Full::Refuse,
        false => wire::Full::Wait,
    };
    loop {
        // SAFETY: the caller's obligation.
        match unsafe { send(msg, send_size, full) } {
            QUEUE_FULL if deadline.remaining_ms() == 0 => {
                // SAFETY: the caller's obligation.
                return MACH_SEND_TIMED_OUT | unsafe { pseudo_receive(msg, send_size as usize) };
            }
            QUEUE_FULL => std::thread::sleep(POLL),
            result => return result,
        }
    }
}

/// The name and disposition a right the kernel took from this task comes back
/// with, as `ipc_kmsg_copyout_object` answers them. A copied or made right is
/// one more than the task had.
fn hand_back(name: Name, disposition: u32) -> (Name, u32) {
    match disposition {
        COPY_SEND => {
            space::mach_port_mod_refs(space::TASK_SELF, name, space::RIGHT_SEND, 1);
        }
        MAKE_SEND => {
            space::mach_port_insert_right(space::TASK_SELF, name, name, MAKE_SEND);
        }
        MAKE_SEND_ONCE => {
            if let Some(address) = space::address_of(name) {
                return (space::insert_send_once(address), MOVE_SEND_ONCE);
            }
        }
        _ => {}
    }
    (name, arrives_as(disposition))
}

/// Give a message that was taken in but never queued back to its sender, as
/// `ipc_kmsg_copyout_pseudo` does: the buffer then holds the message as if it
/// had been received, except that its two ports keep their places. Senders
/// free their own copy of the memory and send the buffer again.
///
/// Answers the `MACH_MSG_VM_*` bits for memory that could not be placed.
///
/// # Safety
///
/// `msg` addresses `size` readable and writable bytes that [`send`] has just
/// accepted as a message.
unsafe fn pseudo_receive(msg: *mut u8, size: usize) -> i32 {
    // SAFETY: the caller's message, of the size it stated.
    let bytes = unsafe { read_message(msg, size) };
    let bits = word(&bytes, 0);
    let (remote, remote_disposition) =
        hand_back(word(&bytes, REMOTE_PORT_AT), bits & BITS_PORTS_MASK);
    let (local, local_disposition) = hand_back(
        word(&bytes, LOCAL_PORT_AT),
        (bits >> BITS_LOCAL_SHIFT) & BITS_PORTS_MASK,
    );
    let ports = BITS_PORTS_MASK | BITS_PORTS_MASK << BITS_LOCAL_SHIFT;
    let returned = (bits & !ports) | remote_disposition | local_disposition << BITS_LOCAL_SHIFT;

    let mut unplaced = 0;
    let mut place = |contents: &[u8]| {
        ool::place(contents).unwrap_or_else(|code| {
            unplaced |= copyout_failure(code);
            0
        })
    };
    let count = match bits & BITS_COMPLEX {
        0 => 0,
        _ => word(&bytes, HEADER),
    };
    let mut descriptors = Vec::new();
    let mut at = HEADER + BODY;
    for _ in 0..count {
        let Ok((descriptor, len)) = Descriptor::parse(&bytes, at) else {
            break;
        };
        at += len;
        // Memory the sender gave up is not moved: it left and came back.
        let back = match descriptor {
            Descriptor::Port { name, disposition } => {
                let (name, disposition) = hand_back(name, disposition);
                Descriptor::Port { name, disposition }
            }
            Descriptor::Ports {
                address,
                count,
                disposition,
                deallocate,
            } => {
                let mut names = vec![0u8; count as usize * size_of::<Name>()];
                let _ = local::read(address, &mut names);
                for name in names.chunks_exact_mut(size_of::<Name>()) {
                    let (back, _) = hand_back(word(name, 0), disposition);
                    name.copy_from_slice(&back.to_le_bytes());
                }
                let placed = place(&names);
                if deallocate {
                    // SAFETY: memory the sender said it was done with.
                    unsafe {
                        super::vm::vm_deallocate(space::TASK_SELF, address, names.len() as u64)
                    };
                }
                Descriptor::Ports {
                    address: placed,
                    count,
                    disposition: arrives_as(disposition),
                    deallocate: true,
                }
            }
            Descriptor::Memory {
                address,
                size,
                copy,
                deallocate: false,
                volatile,
            } => {
                let mut contents = vec![0u8; size as usize];
                let _ = local::read(address, &mut contents);
                let address = place(&contents);
                Descriptor::Memory {
                    address,
                    size: if address == 0 { 0 } else { size },
                    copy,
                    deallocate: copy == VIRTUAL_COPY,
                    volatile,
                }
            }
            given_up => given_up,
        };
        back.write(&mut descriptors);
    }
    // SAFETY: the header and the descriptors `parse` found within `size`, each
    // written over the one it was read from, which is as long.
    unsafe {
        write_word(msg, 0, returned);
        write_word(msg, REMOTE_PORT_AT, remote);
        write_word(msg, LOCAL_PORT_AT, local);
        core::ptr::copy_nonoverlapping(
            descriptors.as_ptr(),
            msg.add(HEADER + BODY),
            descriptors.len(),
        );
    }
    unplaced
}

/// The `MACH_MSG_VM_*` bit that says why out-of-line memory was not placed.
fn copyout_failure(code: i32) -> i32 {
    match code {
        KERN_RESOURCE_SHORTAGE => MACH_MSG_VM_KERNEL,
        _ => MACH_MSG_VM_SPACE,
    }
}

/// # Safety
///
/// `msg` addresses a `mach_msg_header_t` and `send_size` readable bytes.
unsafe fn send(msg: *const u8, send_size: u32, full: wire::Full) -> i32 {
    let size = send_size as usize;
    if !(HEADER..=MAX_INLINE).contains(&size) {
        return MACH_SEND_TOO_LARGE;
    }
    // SAFETY: the caller's message, of the size it stated.
    let bytes = unsafe { read_message(msg, size) };

    let bits = word(&bytes, 0) & !envelope::FROM_KERNEL;
    let remote_name = word(&bytes, 8);
    let local_name = word(&bytes, 12);
    let id = word(&bytes, 20) as i32;

    let destination = match space::destination(remote_name) {
        Ok((address, _)) => address,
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
    // Every right leaves this task's space through here, and `failure` puts it
    // back if the message never goes.
    let mut take = |name: Name, disposition: u32, pending: &mut Vec<Pending>| {
        let (mut reference, held) = export(name, disposition)?;
        attach(&mut reference, held.as_ref(), &mut fds, &mut claims);
        pending.extend(held);
        Ok::<_, i32>(reference)
    };
    let reply = match take(local_name, local_disposition, &mut pending) {
        Ok(reference) => reference,
        Err(code) => return failure(pending, code),
    };

    let mut records = Vec::new();
    let mut references = Vec::new();
    // Out-of-line memory as `(address, size)`, in the order the records use.
    let mut regions = Vec::new();
    let mut memory_len = 0u64;
    let mut payload_at = HEADER;

    if bits & BITS_COMPLEX != 0 {
        if size < HEADER + BODY {
            return failure(pending, MACH_SEND_INVALID_DATA);
        }
        let count = word(&bytes, HEADER);
        let mut at = HEADER + BODY;
        for _ in 0..count {
            let (descriptor, len) = match Descriptor::parse(&bytes, at) {
                Ok(parsed) => parsed,
                Err(code) => return failure(pending, code),
            };
            at += len;
            let first = references.len() as u64;
            let record = match descriptor {
                Descriptor::Port { name, disposition } => {
                    if references.len() >= MAX_RIGHTS {
                        return failure(pending, MACH_SEND_TOO_LARGE);
                    }
                    match take(name, disposition, &mut pending) {
                        Ok(reference) => references.push(reference),
                        Err(code) => return failure(pending, code),
                    }
                    Record {
                        kind: descriptor::PORT,
                        disposition: arrives_as(disposition) as u8,
                        copy: 0,
                        count: 1,
                        at: first,
                    }
                }
                Descriptor::Ports {
                    address,
                    count,
                    disposition,
                    deallocate,
                } => {
                    if references.len() + count as usize > MAX_RIGHTS {
                        return failure(pending, MACH_SEND_TOO_LARGE);
                    }
                    let mut names = vec![0u8; count as usize * size_of::<Name>()];
                    if local::read(address, &mut names).is_err() {
                        return failure(pending, MACH_SEND_INVALID_MEMORY);
                    }
                    for name in names.chunks_exact(size_of::<Name>()) {
                        match take(word(name, 0), disposition, &mut pending) {
                            Ok(reference) => references.push(reference),
                            Err(code) => return failure(pending, code),
                        }
                    }
                    if deallocate {
                        let size = names.len() as u64;
                        pending.push(Pending::Deallocate { address, size });
                    }
                    Record {
                        kind: descriptor::OOL_PORTS,
                        disposition: arrives_as(disposition) as u8,
                        copy: VIRTUAL_COPY,
                        count,
                        at: first,
                    }
                }
                Descriptor::Memory {
                    address,
                    size,
                    copy,
                    deallocate,
                    volatile,
                } => {
                    if copy != PHYSICAL_COPY && copy != VIRTUAL_COPY {
                        return failure(pending, MACH_SEND_INVALID_TYPE);
                    }
                    let size_bytes = u64::from(size);
                    regions.push((address, size_bytes));
                    if deallocate {
                        pending.push(Pending::Deallocate {
                            address,
                            size: size_bytes,
                        });
                    }
                    let record = Record {
                        kind: match volatile {
                            true => descriptor::OOL_VOLATILE,
                            false => descriptor::OOL,
                        },
                        disposition: 0,
                        copy,
                        count: size,
                        at: memory_len,
                    };
                    memory_len += size_bytes;
                    record
                }
            };
            records.push(record);
        }
        payload_at = at;
    }

    let mut payload = &bytes[payload_at..];
    let envelope_len = envelope::FIXED + records.len() * RECORD + references.len() * REFERENCE;
    let mut spilled = None;
    if envelope_len + payload.len() > wire::MAX_MESSAGE {
        spilled = Some((memory_len, payload.len()));
        regions.push((payload.as_ptr() as u64, payload.len() as u64));
        memory_len += payload.len() as u64;
        payload = &[];
    }

    // Held until the send is done, so the receiver gets its own descriptor for
    // the object before this one is closed.
    let memory = match ool::gather(&regions) {
        Ok(memory) => memory,
        Err(code) => return failure(pending, code),
    };
    let memory_at = memory.as_ref().map(|object| {
        fds.push(object.as_raw_fd());
        (fds.len() - 1, memory_len)
    });
    // Last, and named by nothing in the envelope, so the receiver closes it
    // with whatever else it did not take.
    let sockets: Vec<_> = pending
        .iter()
        .filter_map(|held| match held {
            Pending::File { file, .. } => handoff::Kept::socket(file),
            _ => None,
        })
        .collect();
    let moves_receive = pending
        .iter()
        .any(|held| matches!(held, Pending::Receive { .. }));
    let token = match handoff::NEEDED && (moves_receive || !sockets.is_empty()) {
        true => match handoff::Token::new() {
            Ok(token) => Some(token),
            Err(_) => return failure(pending, MACH_SEND_NO_BUFFER),
        },
        false => None,
    };
    if let Some(token) = &token {
        if fds.len() >= wire::MAX_FDS {
            return failure(pending, MACH_SEND_TOO_LARGE);
        }
        fds.push(token.far());
    }
    let carried = Carried {
        reply,
        records,
        references,
        memory: memory_at,
        spilled,
    };
    let wire_bytes = encode(bits, id, &carried, payload);
    if wire_bytes.len() > wire::MAX_MESSAGE {
        return failure(pending, MACH_SEND_TOO_LARGE);
    }

    match wire::send_unless(destination, &wire_bytes, &fds, full) {
        Ok(()) => {
            let mut kept = sockets;
            for held in pending {
                match (held, &token) {
                    (Pending::Receive { moved: right, .. }, Some(_)) => {
                        kept.push(handoff::Kept::Right(right));
                    }
                    (held, _) => held.commit(),
                }
            }
            if let Some(token) = token {
                handoff::hold(token, kept);
            }
            // A send-once right is spent by the message that used it, and the
            // destination's own right is released when it was moved.
            if bits & BITS_PORTS_MASK == MOVE_SEND
                || matches!(space::destination(remote_name), Ok((_, true)))
            {
                super::space::mach_port_deallocate(space::TASK_SELF, remote_name);
            }
            MACH_MSG_SUCCESS
        }
        Err(error) => {
            let code = match error.errno() {
                Some(libc::ENOBUFS | libc::EAGAIN) => QUEUE_FULL,
                errno => send_failure(errno.unwrap_or(libc::ECONNREFUSED)),
            };
            failure(pending, code)
        }
    }
}

/// `boolean_t voucher_mach_msg_set(mach_msg_header_t *)`: attach the calling
/// thread's voucher to a message, and say whether there was one. No thread
/// here has a voucher.
pub extern "C" fn voucher_mach_msg_set(_msg: *mut c_void) -> i32 {
    0
}

/// Say once that a descriptor of `kind` was refused, since a guest that sends
/// one is left with nothing but `MACH_SEND_INVALID_TYPE` to go on.
fn announce_unsupported(kind: u8) {
    /// `MACH_MSG_GUARDED_PORT_DESCRIPTOR`.
    const GUARDED_PORT: u8 = 4;
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        match kind {
            GUARDED_PORT => eprintln!(
                "rosemary: mach_msg refused a guarded port descriptor, which is not supported"
            ),
            _ => eprintln!("rosemary: mach_msg refused a descriptor of unknown type {kind}"),
        }
    }
}

/// Take the next message for `rcv_name` that `takes` accepts, and the port it
/// actually arrived on - which is a member when the caller is receiving on a
/// port set. One it turns down stays queued.
fn next_message(
    rcv_name: Name,
    timeout_ms: i32,
    takes: Option<&dyn Fn(&[u8]) -> bool>,
) -> Result<(Arrival, Name), i32> {
    if let Some(port) = space::receiver(rcv_name) {
        return match port.receive_if(timeout_ms, takes) {
            Ok(Some(arrival)) => Ok((arrival, rcv_name)),
            Ok(None) => Err(MACH_RCV_TIMED_OUT),
            Err(error) => Err(receive_failure(&error)),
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
    let fds: Vec<_> = ports.iter().map(|(_, port)| port.fd()).collect();
    let deadline = wire::Deadline::after(timeout_ms);
    loop {
        let Some(index) = wire::poll_any(&fds, deadline.remaining_ms()) else {
            return Err(MACH_RCV_TIMED_OUT);
        };
        let (name, port) = &ports[index];
        match port.receive_if(0, takes) {
            Ok(Some(arrival)) => return Ok((arrival, *name)),
            // Another thread receiving on the same set took it first, or it
            // was refused; either way the wait goes on.
            Ok(None) => continue,
            Err(error) => return Err(receive_failure(&error)),
        }
    }
}

/// A port whose socket can no longer receive has, in effect, been destroyed.
fn receive_failure(error: &std::io::Error) -> i32 {
    match error.kind() {
        std::io::ErrorKind::UnexpectedEof => MACH_RCV_PORT_DIED,
        _ => MACH_RCV_INVALID_NAME,
    }
}

/// What an envelope says of the message behind it.
struct Layout {
    id: i32,
    complex: bool,
    records: Vec<Record>,
    reference_count: usize,
    payload_len: usize,
    memory_fd: i32,
    memory_len: u64,
    /// Where in the memory object the payload is, if it is not in the datagram.
    spill: Option<u64>,
    from_kernel: bool,
}

impl Layout {
    /// `None` for a datagram that is no message, or whose parts run past it.
    fn parse(bytes: &[u8]) -> Option<Layout> {
        if bytes.len() < envelope::FIXED
            || word(bytes, 0) != envelope::MAGIC
            || word(bytes, 4) != envelope::VERSION
        {
            return None;
        }
        let count = word(bytes, envelope::RECORDS_AT) as usize;
        let reference_count = word(bytes, envelope::REFERENCES_AT) as usize;
        let payload_len = word(bytes, envelope::PAYLOAD_AT) as usize;
        let long = |at: usize| Some(u64::from_le_bytes(bytes[at..at + 8].try_into().ok()?));
        let memory_len = long(envelope::MEMORY_LEN_AT)?;
        let spill = Some(long(envelope::SPILL_AT)?).filter(|at| *at != envelope::INLINE);
        let payload_at = envelope::FIXED + count * RECORD + reference_count * REFERENCE;
        let holds_payload = match spill {
            Some(at) => at
                .checked_add(payload_len as u64)
                .is_some_and(|end| end <= memory_len),
            None => bytes.len() >= payload_at + payload_len,
        };
        if reference_count > MAX_RIGHTS || bytes.len() < payload_at || !holds_payload {
            return None;
        }
        let records: Vec<Record> = (0..count)
            .filter_map(|i| Record::decode(&bytes[envelope::FIXED + i * RECORD..]))
            .collect();
        if !records
            .iter()
            .all(|record| record.fits(reference_count, memory_len))
        {
            return None;
        }
        Some(Layout {
            id: word(bytes, envelope::ID_AT) as i32,
            complex: count > 0 || word(bytes, envelope::BITS_AT) & BITS_COMPLEX != 0,
            records,
            reference_count,
            payload_len,
            memory_fd: word(bytes, envelope::MEMORY_FD_AT) as i32,
            memory_len,
            spill,
            from_kernel: word(bytes, envelope::BITS_AT) & envelope::FROM_KERNEL != 0,
        })
    }

    /// The bytes of the body and its descriptors as the receiver is given them.
    fn body(&self) -> usize {
        match self.complex {
            true => BODY + self.records.iter().map(Record::received_len).sum::<usize>(),
            false => 0,
        }
    }

    /// `msgh_size` as the receiver is given it.
    fn size(&self) -> usize {
        HEADER + self.body() + self.payload_len
    }
}

/// The `msgh_size` and `msgh_id` of the next message on `port`, which stays
/// queued. `None` when none is waiting.
pub(super) fn waiting(port: &Receiver) -> Option<(u32, i32)> {
    let layout = Layout::parse(&port.peek().ok()??)?;
    Some((layout.size() as u32, layout.id))
}

/// Receive one waiting message on `rcv_name` without blocking, as a kqueue's
/// `EVFILT_MACHPORT` registration with `MACH_RCV_MSG` does when it fires.
/// Answers the result and the bytes the message filled, trailer included;
/// `None` if no message was waiting.
///
/// # Safety
///
/// `msg` addresses `rcv_size` writable bytes.
pub(crate) unsafe fn receive_waiting(
    msg: *mut u8,
    rcv_size: u32,
    rcv_name: Name,
    option: i32,
) -> Option<(i32, u32)> {
    // SAFETY: as this function's own contract.
    let result = unsafe { receive(msg, rcv_size, rcv_name, 0, option) };
    let header_written = rcv_size as usize >= HEADER;
    let filled = match result {
        MACH_RCV_TIMED_OUT => return None,
        // SAFETY: a received message's header and trailer lie in the buffer.
        MACH_MSG_SUCCESS => unsafe {
            let size = msg.add(4).cast::<u32>().read_unaligned();
            size + msg.add(size as usize + 4).cast::<u32>().read_unaligned()
        },
        // `MACH_RCV_LARGE` leaves the size the message needs in the header.
        // FIXME (ACCURACY): without it the size is lost with the message, so
        // the event reports none where Darwin reports the size it needed.
        // SAFETY: the header was written when the buffer holds one.
        MACH_RCV_TOO_LARGE if option & RCV_LARGE != 0 && header_written => unsafe {
            msg.add(4).cast::<u32>().read_unaligned()
        },
        _ => 0,
    };
    Some((result, filled))
}

/// # Safety
///
/// `msg` addresses `rcv_size` writable bytes.
unsafe fn receive(
    msg: *mut u8,
    rcv_size: u32,
    rcv_name: Name,
    timeout_ms: i32,
    option: i32,
) -> i32 {
    let large = option & RCV_LARGE != 0;
    let elements = ((option >> TRAILER_ELEMENTS_SHIFT) & TRAILER_ELEMENTS_MASK) as usize;
    let trailer_size = trailer::SIZES[elements.min(trailer::SIZES.len() - 1)];
    let fits = |size: usize| size + trailer_size <= rcv_size as usize;
    // With `MACH_RCV_LARGE` a message the buffer has no room for stays queued,
    // for a second call with a bigger one or for another thread's.
    let takes = |bytes: &[u8]| Layout::parse(bytes).is_none_or(|layout| fits(layout.size()));
    let takes: Option<&dyn Fn(&[u8]) -> bool> = match large {
        true => Some(&takes),
        false => None,
    };
    let (arrival, arrived_on) = match next_message(rcv_name, timeout_ms, takes) {
        Ok(found) => found,
        Err(code) => return code,
    };
    let mut message = match arrival {
        Arrival::Message(message) => message,
        Arrival::Left(bytes) => {
            if let Some(layout) = Layout::parse(&bytes)
                && rcv_size as usize >= HEADER
            {
                let size = layout.size() as u32;
                // SAFETY: at least a header's worth of the caller's buffer,
                // just checked.
                unsafe { write_header(msg, 0, size, MACH_PORT_NULL, arrived_on, layout.id) };
            }
            return MACH_RCV_TOO_LARGE;
        }
    };
    let Some(layout) = Layout::parse(&message.bytes) else {
        return MACH_RCV_BODY_ERROR;
    };
    let size = layout.size();
    // The message is destroyed, which is what dropping `message` does -
    // including any rights it carried.
    if !fits(size) {
        return MACH_RCV_TOO_LARGE;
    }
    let body = layout.body();
    let complex = layout.complex;
    let Layout {
        id,
        records,
        reference_count,
        payload_len,
        memory_fd,
        memory_len,
        spill,
        from_kernel,
        ..
    } = layout;
    let references_at = envelope::FIXED + records.len() * RECORD;
    let payload_at = references_at + reference_count * REFERENCE;

    // A memory object that does not hold what its sender said makes the whole
    // message unreadable, so it is refused before any right in it is adopted.
    let memory = match memory_len {
        0 => None,
        len => {
            let object = usize::try_from(memory_fd)
                .ok()
                .and_then(|index| message.take_fd(index))
                // SAFETY: a descriptor that arrived over `SCM_RIGHTS`, now
                // owned by this process.
                .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
            match object.and_then(|object| ool::Arrived::map(object, len)) {
                Some(arrived) => Some(arrived),
                None => return MACH_RCV_BODY_ERROR,
            }
        }
    };

    // Every right in the message enters this task's space before any of it is
    // written out, so a failure part-way cannot leave the caller holding names
    // for rights it was never told about.
    let reply = Reference::decode(&message.bytes[envelope::REPLY_AT..]).unwrap_or(Reference::NONE);
    let reply_name = reply.adopt(&mut message);
    let names: Vec<Name> = (0..reference_count)
        .map(|i| {
            let at = references_at + i * REFERENCE;
            let reference = Reference::decode(&message.bytes[at..]).unwrap_or(Reference::NONE);
            reference.adopt(&mut message)
        })
        .collect();

    // Out-of-line memory that cannot be placed arrives as nothing, and the
    // receive says why, as `ipc_kmsg_copyout_body` does.
    let mut unplaced = 0;
    let mut place = |bytes: &[u8]| {
        ool::place(bytes).unwrap_or_else(|code| {
            unplaced |= copyout_failure(code);
            0
        })
    };
    let mut descriptors = Vec::with_capacity(body);
    if complex {
        descriptors.extend_from_slice(&(records.len() as u32).to_le_bytes());
    }
    for record in &records {
        let at = record.at as usize;
        let disposition = u32::from(record.disposition);
        let received = match record.kind {
            descriptor::PORT => Descriptor::Port {
                name: names[at],
                disposition,
            },
            descriptor::OOL_PORTS => {
                let carried = &names[at..at + record.count as usize];
                let array: Vec<u8> = carried.iter().flat_map(|name| name.to_le_bytes()).collect();
                let address = place(&array);
                if address == 0 {
                    for name in carried {
                        destroy_port(*name, disposition);
                    }
                }
                Descriptor::Ports {
                    address,
                    count: record.count,
                    disposition,
                    deallocate: true,
                }
            }
            kind => {
                let size = u64::from(record.count);
                let bytes = match &memory {
                    Some(memory) => memory.bytes(record.at, size),
                    None => &[],
                };
                let address = place(bytes);
                Descriptor::Memory {
                    address,
                    size: match address {
                        0 => 0,
                        _ => record.count,
                    },
                    copy: record.copy,
                    deallocate: record.copy == VIRTUAL_COPY,
                    volatile: kind == descriptor::OOL_VOLATILE,
                }
            }
        };
        received.write(&mut descriptors);
    }
    let payload = match (spill, &memory) {
        (Some(at), Some(memory)) => memory.bytes(at, payload_len as u64),
        _ => &message.bytes[payload_at..payload_at + payload_len],
    };

    let mut bits =
        (reply.disposition as u32 & BITS_PORTS_MASK) | (MOVE_RECEIVE << BITS_LOCAL_SHIFT);
    if complex {
        bits |= BITS_COMPLEX;
    }

    // SAFETY: `size + trailer_size` bytes of the caller's buffer, checked above.
    unsafe {
        write_header(msg, bits, size as u32, reply_name, arrived_on, id);
        core::ptr::copy_nonoverlapping(descriptors.as_ptr(), msg.add(HEADER), descriptors.len());
        core::ptr::copy_nonoverlapping(payload.as_ptr(), msg.add(HEADER + body), payload.len());
        // The trailer, which `msgh_size` does not count and `rcv_size` must.
        write_word(msg, size, TRAILER_FORMAT_0);
        write_word(msg, size + 4, trailer_size as u32);
        // Zeroed first: the elements past the audit token are labels and
        // contexts this transport never has, and Darwin leaves them zero too.
        core::ptr::write_bytes(msg.add(size + TRAILER), 0, trailer_size - TRAILER);
        if elements as u32 >= trailer::SEQNO {
            // FIXME (ACCURACY): ports keep no sequence numbers, so it reads zero.
            write_word(msg, size + trailer::SEQNO_AT, 0);
        }
        if elements as u32 >= trailer::SENDER {
            let audit = match from_kernel {
                true => KERNEL_AUDIT_TOKEN,
                false => audit_token(message.sender),
            };
            // `security_token_t` is the sender's euid and egid.
            write_word(msg, size + trailer::SENDER_AT, audit[1]);
            write_word(msg, size + trailer::SENDER_AT + 4, audit[2]);
            if elements as u32 >= trailer::AUDIT {
                for (i, word) in audit.iter().enumerate() {
                    write_word(msg, size + trailer::AUDIT_AT + i * 4, *word);
                }
            }
        }
    }
    match unplaced {
        0 => MACH_MSG_SUCCESS,
        why => MACH_RCV_BODY_ERROR | why,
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

/// Where these fields sit in a `mach_msg_header_t`.
const SIZE_AT: usize = 4;
const REMOTE_PORT_AT: usize = 8;
const LOCAL_PORT_AT: usize = 12;

/// `mach_msg_return_t mach_msg_send(mach_msg_header_t *)`: [`mach_msg`]'s send
/// half, of the size the header states, with no timeout.
///
/// # Safety
///
/// `msg` addresses a whole message of the size its header states.
pub unsafe extern "C" fn mach_msg_send(msg: *mut c_void) -> i32 {
    if msg.is_null() {
        return MACH_SEND_INVALID_DATA;
    }
    // SAFETY: the caller's header.
    let size = unsafe { msg.cast::<u8>().add(SIZE_AT).cast::<u32>().read_unaligned() };
    // SAFETY: the caller's obligation.
    unsafe { mach_msg(msg, SEND_MSG, size, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL) }
}

/// `mach_msg_return_t mach_msg_receive(mach_msg_header_t *)`: [`mach_msg`]'s
/// receive half, into a buffer of the header's `msgh_size` on its
/// `msgh_local_port`, with no timeout.
///
/// # Safety
///
/// `msg` addresses a writable buffer of the size its header states.
pub unsafe extern "C" fn mach_msg_receive(msg: *mut c_void) -> i32 {
    if msg.is_null() {
        return MACH_RCV_INVALID_DATA;
    }
    let header = msg.cast::<u8>();
    // SAFETY: the caller's header.
    let (size, local) = unsafe {
        (
            header.add(SIZE_AT).cast::<u32>().read_unaligned(),
            header.add(LOCAL_PORT_AT).cast::<Name>().read_unaligned(),
        )
    };
    // SAFETY: the caller's obligation.
    unsafe { mach_msg(msg, RCV_MSG, 0, size, local, 0, MACH_PORT_NULL) }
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
        let sent = unsafe { send_waiting(msg, send_size, option, timeout) };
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
        return unsafe { receive(msg, rcv_size, rcv_name, timeout_ms, option) };
    }
    MACH_MSG_SUCCESS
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
        let sent = unsafe { send_waiting(msg.cast(), send_size, option, timeout) };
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
                option,
            )
        };
    }
    MACH_MSG_SUCCESS
}

/// `void mach_msg_destroy(mach_msg_header_t *)`
///
/// Releases every right and every out-of-line region in a message the caller
/// has decided not to act on. The rights are already in this task's space by
/// the time a receiver sees them, so skipping this leaks a name per message -
/// which is what turns a server loop that discards unknown messages into one
/// that runs out of names.
///
/// # Safety
///
/// `msg` addresses a `mach_msg_header_t` and the body it describes.
pub unsafe extern "C" fn mach_msg_destroy(msg: *mut c_void) {
    if msg.is_null() {
        return;
    }
    let msg = msg.cast::<u8>();
    // SAFETY: a message whose header states its own size.
    let (bits, size) = unsafe {
        (
            msg.cast::<u32>().read_unaligned(),
            msg.add(4).cast::<u32>().read_unaligned() as usize,
        )
    };
    // SAFETY: as above, and the size is the message's own.
    let bytes = unsafe { read_message(msg, size.clamp(HEADER, MAX_INLINE)) };

    destroy_port(word(&bytes, 8), bits & BITS_PORTS_MASK);
    if bits & BITS_COMPLEX == 0 || bytes.len() < HEADER + BODY {
        return;
    }
    let count = word(&bytes, HEADER);
    let mut at = HEADER + BODY;
    for _ in 0..count {
        let Ok((descriptor, len)) = Descriptor::parse(&bytes, at) else {
            return;
        };
        at += len;
        match descriptor {
            Descriptor::Port { name, disposition } => destroy_port(name, disposition),
            // Volatile memory is left alone, as libsyscall's own leaves it.
            Descriptor::Memory {
                address,
                size,
                deallocate: true,
                volatile: false,
                ..
            } => {
                // SAFETY: memory the message said was the receiver's to free.
                unsafe { super::vm::vm_deallocate(space::TASK_SELF, address, u64::from(size)) };
            }
            Descriptor::Memory { .. } => {}
            Descriptor::Ports {
                address,
                count,
                disposition,
                deallocate,
            } => {
                let step = size_of::<Name>() as u64;
                for i in 0..u64::from(count) {
                    let mut name = [0u8; size_of::<Name>()];
                    if local::read(address + i * step, &mut name).is_err() {
                        break;
                    }
                    destroy_port(Name::from_le_bytes(name), disposition);
                }
                if deallocate {
                    let size = u64::from(count) * step;
                    // SAFETY: the array the message said was the receiver's to free.
                    unsafe { super::vm::vm_deallocate(space::TASK_SELF, address, size) };
                }
            }
        }
    }
}

/// Release the right a message holds in `name` under `disposition`, as
/// libsyscall's `mach_msg_destroy_port` does.
///
/// FIXME (ACCURACY): Darwin makes a `MAKE_SEND` or `MAKE_SEND_ONCE` right only
/// to destroy it, which a make-send count or a send-once notification can
/// observe; here neither is made.
fn destroy_port(name: Name, disposition: u32) {
    if name == MACH_PORT_NULL || name == MACH_PORT_DEAD {
        return;
    }
    match disposition {
        MOVE_SEND | MOVE_SEND_ONCE => {
            super::space::mach_port_deallocate(space::TASK_SELF, name);
        }
        // A receive right that arrived is the port itself, so it is destroyed.
        MOVE_RECEIVE => {
            space::destroy(name);
        }
        _ => {}
    }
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

    /// Send to `port` without waiting until it has no room, and say what the
    /// last send answered.
    fn fill(port: Name) -> i32 {
        const ENOUGH: usize = 1 << 16;
        let mut sent = message(0, port, MACH_PORT_NULL, 1, &[0; 1024]);
        for _ in 0..ENOUGH {
            // SAFETY: `sent` is a whole message of the size in its header.
            let rc = unsafe {
                mach_msg(
                    sent.as_mut_ptr().cast(),
                    SEND_MSG | SEND_TIMEOUT,
                    sent.len() as u32,
                    0,
                    MACH_PORT_NULL,
                    0,
                    MACH_PORT_NULL,
                )
            };
            if rc != MACH_MSG_SUCCESS {
                return rc;
            }
        }
        MACH_MSG_SUCCESS
    }

    #[test]
    fn a_send_to_a_full_port_times_out() {
        assert_eq!(fill(allocate_receive()), MACH_SEND_TIMED_OUT);
    }

    /// Send or receive the message in `buf` without waiting.
    fn try_msg(buf: &mut [u8], option: i32, size: usize, port: Name) -> i32 {
        let (send, receive) = match option {
            SEND_MSG => (size as u32, 0),
            _ => (0, size as u32),
        };
        // SAFETY: `buf` holds `size` bytes.
        unsafe {
            mach_msg(
                buf.as_mut_ptr().cast(),
                option | SEND_TIMEOUT | RCV_TIMEOUT,
                send,
                receive,
                port,
                0,
                MACH_PORT_NULL,
            )
        }
    }

    fn drain(port: Name) {
        while try_msg(&mut [0; 2048], RCV_MSG, 2048, port) == MACH_MSG_SUCCESS {}
    }

    /// A one-descriptor message to `port`, and its size.
    fn with_descriptor(port: Name, descriptor: Descriptor) -> Vec<u8> {
        let mut body = 1u32.to_le_bytes().to_vec();
        descriptor.write(&mut body);
        message(BITS_COMPLEX | COPY_SEND, port, MACH_PORT_NULL, 7, &body)
    }

    #[test]
    fn a_timed_out_send_hands_its_memory_back_at_a_new_address() {
        let port = allocate_receive();
        space::mach_port_insert_right(space::TASK_SELF, port, port, MAKE_SEND);
        assert_eq!(fill(port), MACH_SEND_TIMED_OUT);

        let mut contents = *b"out of line";
        let address = contents.as_mut_ptr() as u64;
        let mut sent = with_descriptor(
            port,
            Descriptor::Memory {
                address,
                size: contents.len() as u32,
                copy: VIRTUAL_COPY,
                deallocate: false,
                volatile: false,
            },
        );
        // `write` marks a virtual copy as the receiver's to deallocate.
        sent[HEADER + BODY + descriptor::DEALLOCATE_AT] = 0;
        let size = sent.len();
        assert_eq!(try_msg(&mut sent, SEND_MSG, size, 0), MACH_SEND_TIMED_OUT);
        assert_eq!(word(&sent, 0), BITS_COMPLEX | MOVE_SEND);
        assert_eq!(word(&sent, REMOTE_PORT_AT), port);
        contents.fill(0);
        drain(port);

        assert_eq!(try_msg(&mut sent, SEND_MSG, size, 0), MACH_MSG_SUCCESS);
        let mut got = vec![0u8; 256];
        assert_eq!(try_msg(&mut got, RCV_MSG, 256, port), MACH_MSG_SUCCESS);
        let Ok((Descriptor::Memory { address, size, .. }, _)) =
            Descriptor::parse(&got, HEADER + BODY)
        else {
            panic!("no memory arrived");
        };
        let mut arrived = vec![0u8; size as usize];
        local::read(address, &mut arrived).unwrap();
        assert_eq!(arrived, b"out of line");
        space::destroy(port);
    }

    #[test]
    fn a_timed_out_send_hands_a_receive_right_back_under_its_name() {
        let port = allocate_receive();
        assert_eq!(fill(port), MACH_SEND_TIMED_OUT);
        let moved = allocate_receive();
        let mut sent = with_descriptor(
            port,
            Descriptor::Port {
                name: moved,
                disposition: MOVE_RECEIVE,
            },
        );
        let size = sent.len();
        assert_eq!(try_msg(&mut sent, SEND_MSG, size, 0), MACH_SEND_TIMED_OUT);
        assert!(space::receiver(moved).is_some());
        drain(port);
        assert_eq!(try_msg(&mut sent, SEND_MSG, size, 0), MACH_MSG_SUCCESS);
        assert!(space::receiver(moved).is_none());
        space::destroy(port);
    }

    #[test]
    fn a_moved_destination_gives_up_its_reference() {
        let port = allocate_receive();
        space::mach_port_insert_right(space::TASK_SELF, port, port, MAKE_SEND);
        let mut sent = message(MOVE_SEND, port, MACH_PORT_NULL, 7, b"four");
        let size = sent.len();
        assert_eq!(try_msg(&mut sent, SEND_MSG, size, 0), MACH_MSG_SUCCESS);
        let mut refs = 0;
        // SAFETY: a live local for the out-parameter.
        unsafe { space::mach_port_get_refs(space::TASK_SELF, port, space::RIGHT_SEND, &mut refs) };
        assert_eq!(refs, 0);
        space::destroy(port);
    }

    #[test]
    fn a_full_port_does_not_hold_up_sends_to_another() {
        assert_eq!(fill(allocate_receive()), MACH_SEND_TIMED_OUT);
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut sent = message(0, allocate_receive(), MACH_PORT_NULL, 1, b"eight!!\0");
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
            let _ = done.send(rc);
        });
        let sent = finished.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(sent, Ok(MACH_MSG_SUCCESS));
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

    /// `MACH_RCV_TRAILER_ELEMENTS(MACH_RCV_TRAILER_AUDIT)` asks for the
    /// sender's audit token, which is how a MIG or XPC server learns who
    /// called it.
    #[test]
    fn an_audit_trailer_names_the_sender() {
        const AUDIT: i32 = (trailer::AUDIT as i32) << TRAILER_ELEMENTS_SHIFT;
        let port = allocate_receive();
        let mut sent = message(0, port, MACH_PORT_NULL, 0x1234, b"four");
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
        // SAFETY: 256 writable bytes for the message.
        let rc = unsafe {
            mach_msg(
                buf.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT | AUDIT,
                0,
                buf.len() as u32,
                port,
                1000,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);
        let size = word(&buf, 4) as usize;
        assert_eq!(
            word(&buf, size + 4) as usize,
            trailer::SIZES[trailer::AUDIT as usize]
        );
        let pid = word(&buf, size + trailer::AUDIT_AT + 5 * 4) as i32;
        // Only Linux's kernel says who sent a datagram.
        if cfg!(target_os = "linux") {
            assert_eq!(pid, crate::process::getpid(), "the audit token's pid");
            let euid = word(&buf, size + trailer::AUDIT_AT + 4);
            assert_eq!(
                euid,
                crate::credentials::current().euid,
                "the audit token's euid"
            );
            assert_eq!(
                word(&buf, size + trailer::SENDER_AT),
                euid,
                "the security token"
            );
        }

        // A buffer with room for a plain trailer only is not enough for it.
        let mut sent = message(0, port, MACH_PORT_NULL, 0x1234, b"four");
        // SAFETY: as above.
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
        let mut small = vec![0u8; HEADER + 4 + TRAILER];
        // SAFETY: the buffer's own length.
        let rc = unsafe {
            mach_msg(
                small.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT | AUDIT,
                0,
                small.len() as u32,
                port,
                1000,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_RCV_TOO_LARGE);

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
        descriptor.extend_from_slice(&[0, 0, MOVE_RECEIVE as u8, descriptor::PORT]);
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
            buf[HEADER + BODY + descriptor::DISPOSITION_AT] as u32,
            MOVE_RECEIVE
        );
        assert_eq!(space::address_of(arrived), Some(address));
        assert!(
            space::receiver(arrived).is_some(),
            "and it is a receive right"
        );
        assert_eq!(
            word(&buf, HEADER + BODY + descriptor::PORT_LEN),
            0xdead_beef,
            "the payload follows the descriptors"
        );

        space::destroy(service);
        space::destroy(arrived);
    }

    /// Shared memory handed to a child: the receiver maps the same pages.
    #[test]
    fn a_port_descriptor_carries_a_memory_entry_that_maps_the_same_pages() {
        const READ_WRITE: i32 = 3;
        const NAMED_CREATE: i32 = 0x02_0000;
        const ANYWHERE: i32 = 1;
        let map = |entry: Name| {
            let mut at = 0u64;
            // SAFETY: a local for the out-parameter.
            let rc = unsafe {
                super::super::vm::mach_vm_map(
                    space::TASK_SELF,
                    &mut at,
                    4096,
                    0,
                    ANYWHERE,
                    entry,
                    0,
                    0,
                    READ_WRITE,
                    READ_WRITE,
                    0,
                )
            };
            assert_eq!(rc, KERN_SUCCESS);
            at as *mut u8
        };
        let mut size = 4096u64;
        let mut entry = MACH_PORT_NULL;
        // SAFETY: locals for the out-parameters.
        let rc = unsafe {
            super::super::entry::mach_make_memory_entry_64(
                space::TASK_SELF,
                &mut size,
                0,
                READ_WRITE | NAMED_CREATE,
                &mut entry,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, KERN_SUCCESS);
        let mine = map(entry);
        // SAFETY: a fresh read-write mapping of at least a byte.
        unsafe { *mine = 0x5a };

        let port = allocate_receive();
        let mut descriptor = entry.to_le_bytes().to_vec();
        descriptor.extend_from_slice(&0u32.to_le_bytes());
        descriptor.extend_from_slice(&[0, 0, COPY_SEND as u8, descriptor::PORT]);
        assert_eq!(send_complex(port, &[descriptor], &[]), MACH_MSG_SUCCESS);

        let arrived = take(port, 1000).expect("the message");
        let name = word(&arrived, HEADER + BODY);
        assert_ne!(name, entry, "a fresh name for the arrived right");
        let theirs = map(name);
        // SAFETY: both are live mappings of the same object.
        unsafe {
            assert_eq!(*theirs, 0x5a);
            *theirs = 0xa5;
            assert_eq!(*mine, 0xa5, "the pages are shared, not copied");
        }
        space::destroy(port);
    }

    /// An out-of-line descriptor: 16 bytes, the type at offset 11 as in a port
    /// descriptor.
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

    fn quad(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    /// The receiver's copy is its own: fresh pages, not the sender's address,
    /// and still there after the sender has changed its region.
    #[test]
    fn out_of_line_memory_arrives_as_a_copy_in_the_receivers_own_pages() {
        let port = allocate_receive();
        let mut region: Vec<u8> = (0..20_000u32).map(|i| (i * 7) as u8).collect();
        let expected = region.clone();
        let descriptor = out_of_line(
            descriptor::OOL,
            region.as_ptr() as u64,
            region.len() as u32,
            [0, VIRTUAL_COPY, 0],
        );
        assert_eq!(send_complex(port, &[descriptor], b"tail"), MACH_MSG_SUCCESS);
        region.fill(0);

        let arrived = take(port, 1000).expect("the message");
        let at = HEADER + BODY;
        assert_eq!(word(&arrived, HEADER), 1);
        assert_eq!(arrived[at + descriptor::TYPE_AT], descriptor::OOL);
        assert_eq!(arrived[at + descriptor::COPY_AT], VIRTUAL_COPY);
        assert_eq!(
            arrived[at + descriptor::DEALLOCATE_AT],
            1,
            "a virtual copy is the receiver's to deallocate"
        );
        assert_eq!(word(&arrived, at + descriptor::SIZE_AT), 20_000);
        assert_eq!(
            &arrived[at + descriptor::OOL_LEN..at + descriptor::OOL_LEN + 4],
            b"tail"
        );
        let address = quad(&arrived, at);
        assert_ne!(address, region.as_ptr() as u64);
        // SAFETY: the 20000 bytes the receive placed at `address`.
        let copy = unsafe { std::slice::from_raw_parts(address as *const u8, 20_000) };
        assert_eq!(copy, &expected[..]);

        // SAFETY: the region the message handed over.
        let rc = unsafe { super::super::vm::vm_deallocate(space::TASK_SELF, address, 20_000) };
        assert_eq!(rc, KERN_SUCCESS);
        space::destroy(port);
    }

    #[test]
    fn an_empty_out_of_line_region_arrives_with_no_address() {
        let port = allocate_receive();
        let descriptor = out_of_line(descriptor::OOL, 0x1000, 0, [0, PHYSICAL_COPY, 0]);
        assert_eq!(send_complex(port, &[descriptor], &[]), MACH_MSG_SUCCESS);
        let arrived = take(port, 1000).expect("the message");
        assert_eq!(quad(&arrived, HEADER + BODY), 0);
        assert_eq!(word(&arrived, HEADER + BODY + descriptor::SIZE_AT), 0);
        space::destroy(port);
    }

    #[test]
    fn a_sender_that_deallocates_out_of_line_memory_gives_its_pages_up() {
        const SENT: [u8; 8] = *b"out-line";
        let port = allocate_receive();
        let mut address = 0u64;
        let page = starnix::system::page_size();
        // SAFETY: a live local for the out-parameter.
        let rc = unsafe { super::super::vm::vm_allocate(space::TASK_SELF, &mut address, page, 1) };
        assert_eq!(rc, KERN_SUCCESS);
        // SAFETY: the page just allocated.
        unsafe { (address as *mut [u8; 8]).write(SENT) };
        let descriptor = out_of_line(
            descriptor::OOL,
            address,
            SENT.len() as u32,
            [1, VIRTUAL_COPY, 0],
        );
        assert_eq!(send_complex(port, &[descriptor], &[]), MACH_MSG_SUCCESS);
        // A concurrent test may have been given the address since.
        let mut left = [0; SENT.len()];
        let readable = starnix::memory::read(address as usize, &mut left).is_ok();
        assert!(!readable || left != SENT, "the sender's page is gone");
        let arrived = take(port, 1000).expect("the message");
        // SAFETY: the bytes the receive placed there.
        assert_eq!(
            unsafe { *(quad(&arrived, HEADER + BODY) as *const [u8; 8]) },
            SENT
        );
        space::destroy(port);
    }

    #[test]
    fn unreadable_out_of_line_memory_is_refused_and_the_sender_keeps_its_rights() {
        let port = allocate_receive();
        let target = allocate_receive();
        let held = space::insert_send(space::address_of(target).unwrap());
        let mut moved = held.to_le_bytes().to_vec();
        moved.extend_from_slice(&[0; 6]);
        moved.extend_from_slice(&[MOVE_SEND as u8, descriptor::PORT]);
        let unreadable = out_of_line(descriptor::OOL, 8, 16, [0, PHYSICAL_COPY, 0]);
        assert_eq!(
            send_complex(port, &[moved, unreadable], &[]),
            MACH_SEND_INVALID_MEMORY
        );
        assert_eq!(
            space::address_of(held),
            space::address_of(target),
            "the moved right is still held"
        );
        assert!(take(port, 100).is_none(), "and nothing was sent");
        space::mach_port_deallocate(space::TASK_SELF, held);
        space::destroy(port);
        space::destroy(target);
    }

    /// `MACH_MSG_ALLOCATE` and the rest describe a receive, not a send.
    #[test]
    fn a_copy_option_other_than_physical_or_virtual_is_refused() {
        /// `MACH_MSG_ALLOCATE`.
        const ALLOCATE: u8 = 2;
        let port = allocate_receive();
        let byte = 0u8;
        let descriptor = out_of_line(descriptor::OOL, &raw const byte as u64, 1, [0, ALLOCATE, 0]);
        assert_eq!(
            send_complex(port, &[descriptor], &[]),
            MACH_SEND_INVALID_TYPE
        );
        space::destroy(port);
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
            descriptor::OOL_PORTS,
            names.as_ptr() as u64,
            names.len() as u32,
            [0, PHYSICAL_COPY, MAKE_SEND as u8],
        );
        assert_eq!(send_complex(port, &[descriptor], &[]), MACH_MSG_SUCCESS);

        let arrived = take(port, 1000).expect("the message");
        let at = HEADER + BODY;
        assert_eq!(arrived[at + descriptor::TYPE_AT], descriptor::OOL_PORTS);
        assert_eq!(
            u32::from(arrived[at + descriptor::DISPOSITION_AT]),
            MOVE_SEND
        );
        assert_eq!(word(&arrived, at + descriptor::SIZE_AT), 3);
        let array = quad(&arrived, at);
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

    /// The message's out-of-line memory and the descriptor it travels as are
    /// both released when the receiver throws the message away.
    #[test]
    fn destroying_a_received_message_frees_its_out_of_line_memory() {
        let port = allocate_receive();
        let region = [1u8; 64];
        let descriptor = out_of_line(
            descriptor::OOL,
            region.as_ptr() as u64,
            64,
            [0, VIRTUAL_COPY, 0],
        );
        assert_eq!(send_complex(port, &[descriptor], &[]), MACH_MSG_SUCCESS);
        let arrived = take(port, 1000).expect("the message");
        let address = quad(&arrived, HEADER + BODY);
        assert!(starnix::memory::mapped(address as usize));
        // SAFETY: the message just received, in its own buffer.
        unsafe { mach_msg_destroy(arrived.as_ptr().cast_mut().cast()) };
        assert!(!starnix::memory::mapped(address as usize));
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

    /// Mojo sends what fits its own buffer inline, which is more than one of
    /// the host's datagrams holds.
    #[test]
    fn a_message_larger_than_a_datagram_arrives_whole() {
        for size in [wire::MAX_MESSAGE / 2, 3 * wire::MAX_MESSAGE] {
            sends_and_receives(size);
        }
    }

    fn sends_and_receives(size: usize) {
        let port = allocate_receive();
        let payload: Vec<u8> = (0..size).map(|i| (i / 7) as u8).collect();
        let mut sent = message(0, port, MACH_PORT_NULL, 9, &payload);
        // SAFETY: a whole message of the size in its header.
        let rc = unsafe { mach_msg_send(sent.as_mut_ptr().cast()) };
        assert_eq!(rc, MACH_MSG_SUCCESS);

        let mut buffer = vec![0u8; HEADER + payload.len() + TRAILER];
        // SAFETY: as many writable bytes as stated.
        let rc = unsafe {
            mach_msg(
                buffer.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                buffer.len() as u32,
                port,
                1000,
                MACH_PORT_NULL,
            )
        };
        assert_eq!(rc, MACH_MSG_SUCCESS);
        assert_eq!(word(&buffer, 4) as usize, HEADER + payload.len());
        assert!(buffer[HEADER..HEADER + payload.len()] == payload[..]);
        space::destroy(port);
    }

    #[test]
    fn a_port_that_goes_away_is_reported_to_whoever_asked_about_its_send_right() {
        let port = allocate_receive();
        let notify = allocate_receive();
        // A name of its own, as a right that came from another task has.
        let address = space::address_of(port).unwrap();
        let right = space::insert_send(address);
        let request = |notify| {
            let mut previous = MACH_PORT_NULL;
            // SAFETY: a live local for the name of the last request's port.
            let rc = unsafe {
                space::mach_port_request_notification(
                    space::TASK_SELF,
                    right,
                    space::NOTIFY_DEAD_NAME,
                    0,
                    notify,
                    MAKE_SEND_ONCE,
                    &mut previous,
                )
            };
            assert_eq!(rc, KERN_SUCCESS);
            previous
        };
        assert_eq!(request(notify), MACH_PORT_NULL);
        assert!(take(notify, 200).is_none(), "the port is still there");

        space::destroy(port);
        let told = take(notify, 2000).expect("a dead-name notification");
        assert_eq!(word(&told, 20) as i32, 0o110, "MACH_NOTIFY_DEAD_NAME");
        assert_eq!(word(&told, HEADER + 8), right, "the name that died");
        assert!(
            space::with_right(right, |r| matches!(r, space::Right::Dead { refs: 2 })).unwrap(),
            "a dead name, with a reference for the notification"
        );
        space::destroy(right);
        space::destroy(notify);
    }

    #[test]
    fn a_dead_name_request_can_be_withdrawn() {
        let port = allocate_receive();
        let notify = allocate_receive();
        let right = space::insert_send(space::address_of(port).unwrap());
        for (notify, had_one) in [(notify, false), (MACH_PORT_NULL, true)] {
            let mut previous = MACH_PORT_NULL;
            // SAFETY: a live local for the name of the last request's port.
            let rc = unsafe {
                space::mach_port_request_notification(
                    space::TASK_SELF,
                    right,
                    space::NOTIFY_DEAD_NAME,
                    0,
                    notify,
                    MAKE_SEND_ONCE,
                    &mut previous,
                )
            };
            assert_eq!(rc, KERN_SUCCESS);
            assert_eq!(previous != MACH_PORT_NULL, had_one, "the request replaced");
            space::destroy(previous);
        }
        space::destroy(port);
        assert!(take(notify, 300).is_none(), "nobody asks any more");
        space::destroy(right);
        space::destroy(notify);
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
        descriptor.extend_from_slice(&[0, 0, MOVE_SEND as u8, descriptor::PORT]);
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
        assert!(
            space::address_of(held).is_none(),
            "the sender gave its right away"
        );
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
    #[cfg_attr(windows, ignore = "no fork")]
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
        descriptor.extend_from_slice(&[0, 0, MOVE_RECEIVE as u8, descriptor::PORT]);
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

    /// Firefox's crash helper waits for exactly this to learn the parent quit.
    #[test]
    fn a_send_right_left_behind_by_a_moved_receive_right_counts_as_a_sender() {
        let port = allocate_receive();
        let notify = allocate_receive();
        let mailbox = allocate_receive();
        assert_eq!(
            space::mach_port_insert_right(space::TASK_SELF, port, port, MAKE_SEND),
            0
        );
        let mut descriptor = Vec::new();
        descriptor.extend_from_slice(&1u32.to_le_bytes());
        descriptor.extend_from_slice(&port.to_le_bytes());
        descriptor.extend_from_slice(&0u32.to_le_bytes());
        descriptor.extend_from_slice(&[0, 0, MOVE_RECEIVE as u8, descriptor::PORT]);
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

        request_no_senders(moved, notify);
        assert!(take(notify, 300).is_none(), "the left-behind right is held");
        space::mach_port_deallocate(space::TASK_SELF, port);
        assert!(take(notify, 2000).is_some(), "and then it is not");

        space::destroy(moved);
        space::destroy(notify);
        space::destroy(mailbox);
    }

    /// Firefox's crash helper moves one end's receive right away and keeps
    /// the send right it made at the same name.
    #[test]
    fn moving_a_receive_right_leaves_the_send_right_at_its_name() {
        let port = allocate_receive();
        let mailbox = allocate_receive();
        assert_eq!(
            space::mach_port_insert_right(space::TASK_SELF, port, port, MAKE_SEND),
            0
        );
        let mut descriptor = Vec::new();
        descriptor.extend_from_slice(&1u32.to_le_bytes());
        descriptor.extend_from_slice(&port.to_le_bytes());
        descriptor.extend_from_slice(&0u32.to_le_bytes());
        descriptor.extend_from_slice(&[0, 0, MOVE_RECEIVE as u8, descriptor::PORT]);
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

        assert!(space::receiver(port).is_none());
        assert!(space::address_of(port).is_some(), "a send right is left");
        assert_eq!(space::mach_port_deallocate(space::TASK_SELF, port), 0);
        assert!(space::address_of(port).is_none(), "and it was the last");

        let arrived = take(mailbox, 1000).expect("the message");
        space::destroy(word(&arrived, HEADER + BODY));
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
}
