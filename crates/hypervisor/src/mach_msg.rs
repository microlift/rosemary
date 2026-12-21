//! `mach_msg2_trap`, forwarded to the host's own `mach_msg2_trap` with the
//! guest's options intact: the high half carries routing the host kernel
//! enforces (a kobject call without `MACH64_SEND_KOBJECT_CALL` is an
//! `EXC_GUARD`), so the classic `mach_msg` cannot stand in for it.
//!
//! The guest shares the host process's port namespace, so port names pass
//! through untouched. Out-of-line memory does not: outgoing regions are copied
//! out of guest memory, and incoming ones, which the host kernel mapped into
//! the host process, are copied into new guest mappings.

use machish::memory::Prot;

use crate::arm::page_size;
use crate::kernel::Kernel;
use crate::relay::{self, Message, Outcome};
use crate::space::{ANYWHERE_MIN, Access, Backing};
use crate::task_port::Answer;

/// `MACH64_MSG_VECTOR`: `data` is an array of message vectors, not a message.
pub(crate) const MACH64_MSG_VECTOR: u64 = 1 << 32;
pub(crate) const MACH_SEND_MSG: u64 = 0x1;
pub(crate) const MACH_RCV_MSG: u64 = 0x2;
pub const MACH_RCV_LARGE: u64 = 0x4;
pub const MACH_RCV_TIMEOUT: u64 = 0x100;
pub const MACH_RCV_TOO_LARGE: u32 = 0x1000_4004;

pub(crate) const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
pub(crate) const HEADER_SIZE: usize = 24;
/// `mach_msg_header_t.msgh_id`.
pub(crate) const MSGH_ID: usize = 20;
pub(crate) const BODY_SIZE: usize = 4;
/// `mach_msg_type_descriptor_t.type` is the last byte of each descriptor's second word.
const DESCRIPTOR_TYPE: usize = 11;
/// A port descriptor's `disposition`.
pub(crate) const DESCRIPTOR_DISPOSITION: usize = 10;
pub(crate) const MACH_MSG_TYPE_COPY_SEND: u8 = 19;
pub(crate) const MACH_MSG_TYPE_MAKE_SEND: u8 = 20;
pub(crate) const MACH_MSG_PORT_DESCRIPTOR: u8 = 0;
pub(crate) const MACH_MSG_OOL_DESCRIPTOR: u8 = 1;
const MACH_MSG_OOL_PORTS_DESCRIPTOR: u8 = 2;
const MACH_MSG_OOL_VOLATILE_DESCRIPTOR: u8 = 3;
const MACH_MSG_GUARDED_PORT_DESCRIPTOR: u8 = 4;
pub(crate) const PORT_DESCRIPTOR_SIZE: usize = 12;
pub(crate) const DESCRIPTOR_SIZE: usize = 16;
/// Out-of-line descriptor fields (64-bit layout).
pub(crate) const OOL_DEALLOCATE: usize = 8;
const OOL_SIZE: usize = 12;
/// `mach_msg_trailer_t.msgh_trailer_size`, just past `msgh_size`.
pub(crate) const TRAILER_SIZE_FIELD: usize = 4;

const MACH_SEND_INVALID_MEMORY: u32 = 0x1000_000c;
const MACH_SEND_INVALID_TYPE: u32 = 0x1000_000f;
pub(crate) const MACH_SEND_INVALID_DATA: u32 = 0x1000_0002;
/// Upper bound on one bounced message buffer.
const MAX_MESSAGE: usize = 64 << 20;
const MACH_RCV_INVALID_DATA: u32 = 0x1000_4008;
pub(crate) const MACH_MSG_SUCCESS: u32 = 0;

unsafe extern "C" {
    pub(crate) fn mach_msg2_trap(
        data: *mut u8,
        options: u64,
        msgh_bits_and_send_size: u64,
        msgh_remote_and_local_port: u64,
        msgh_voucher_and_id: u64,
        desc_count_and_rcv_name: u64,
        rcv_size_and_priority: u64,
        timeout: u64,
    ) -> i32;
    static mach_task_self_: u32;
    fn mach_vm_deallocate(task: u32, address: u64, size: u64) -> i32;
    pub(crate) fn mach_msg_destroy(msg: *mut u8);
}

pub(crate) fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

pub(crate) fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// The byte range of each descriptor in a complex message, with its type.
pub(crate) fn descriptors(msg: &[u8]) -> Option<Vec<(usize, u8)>> {
    let count = u32_at(msg.get(..HEADER_SIZE + BODY_SIZE)?, HEADER_SIZE) as usize;
    let mut at = HEADER_SIZE + BODY_SIZE;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let ty = *msg.get(at + DESCRIPTOR_TYPE)?;
        out.push((at, ty));
        at += if ty == MACH_MSG_PORT_DESCRIPTOR {
            PORT_DESCRIPTOR_SIZE
        } else {
            DESCRIPTOR_SIZE
        };
    }
    (at <= msg.len()).then_some(out)
}

/// Element size of an out-of-line descriptor's region, as a count of bytes per unit.
pub(crate) fn ool_unit(ty: u8) -> Option<u64> {
    match ty {
        MACH_MSG_OOL_DESCRIPTOR | MACH_MSG_OOL_VOLATILE_DESCRIPTOR => Some(1),
        MACH_MSG_OOL_PORTS_DESCRIPTOR => Some(4),
        _ => None,
    }
}

/// `task_restartable` MIG subsystem routines, which act on per-task state the
/// guest cannot share with the host process.
const TASK_RESTARTABLE_RANGES_REGISTER: u32 = 8000;
const TASK_RESTARTABLE_RANGES_SYNCHRONIZE: u32 = 8001;
/// A send right as a received port descriptor's disposition.
const MACH_MSG_TYPE_PORT_SEND: u8 = 17;
/// Larger than any request the kernel answers itself.
const MAX_KERNEL_REQUEST: usize = 4096;
/// A MIG reply's id is the request's plus this.
const MIG_REPLY_ID_OFFSET: u32 = 100;
/// `MACH_MSG_TYPE_PORT_SEND_ONCE`, as a received reply's local disposition.
const MACH_MSG_TYPE_PORT_SEND_ONCE: u32 = 18;
const MACH_PORT_NULL: u32 = 0;
/// `NDR_record` for a little-endian host.
const NDR_RECORD: [u8; 8] = [0, 0, 0, 0, 1, 0, 0, 0];
/// `sizeof(mig_reply_error_t)`: header, NDR, return code.
const MIG_REPLY_SIZE: u32 = 36;
/// `mach_msg_trailer_t`: type 0, size 8.
const MIN_TRAILER: [u8; 8] = [0, 0, 0, 0, 8, 0, 0, 0];

/// Answer a MIG request addressed to the guest's task that the kernel
/// implements itself, writing the reply into the guest's receive buffer.
fn kernel_routine(k: &mut Kernel, x: &[u64; 8]) -> Option<u64> {
    let (remote, local) = (x[3] as u32, (x[3] >> 32) as u32);
    let id = (x[4] >> 32) as u32;
    let mut reply = Reply::new(local, id);
    // SAFETY: reads a process-global constant.
    if remote != unsafe { mach_task_self_ } {
        let size = (x[2] >> 32) as usize;
        let read = |k: &Kernel| {
            let mut req = vec![0u8; size.min(MAX_KERNEL_REQUEST)];
            let plain = x[1] & MACH64_MSG_VECTOR == 0;
            (plain && k.space().copy_in(x[0], &mut req).is_ok()).then_some(req)
        };
        if let Some(answer) = crate::task_port::answer(k, remote, id, read) {
            match answer {
                Answer::Simple(kr, args) => reply.simple(kr, &args),
                Answer::Right { name, ty } => reply.right(name, ty as u8),
                Answer::NullPort(args) => reply.with_port(MACH_PORT_NULL, &args),
            }
            return Some(write_reply(k, x, &reply.0));
        }
        if !crate::suspend::answers(id) {
            return None;
        }
        let req = read(k)?;
        let (kr, args) = crate::suspend::routine(k, remote, id, &req)?;
        reply.simple(kr, &args);
        return Some(write_reply(k, x, &reply.0));
    }
    match id {
        // FIXME (ACCURACY): ranges are accepted and never enforced. With one
        // vCPU no thread can be interrupted inside a range, so this only
        // becomes wrong once guest threads run concurrently.
        TASK_RESTARTABLE_RANGES_REGISTER | TASK_RESTARTABLE_RANGES_SYNCHRONIZE => {
            reply.simple(crate::vm::KERN_SUCCESS, &[]);
        }
        _ => {
            let size = (x[2] >> 32) as usize;
            let mut req = vec![0u8; size.min(MAX_KERNEL_REQUEST)];
            if k.space().copy_in(x[0], &mut req).is_err() {
                return Some(u64::from(MACH_SEND_INVALID_DATA));
            }
            if let Some(region) = crate::vm::region(k, id, &req) {
                match region {
                    // The object name is always the null port.
                    Ok(args) => reply.with_port(MACH_PORT_NULL, &args),
                    Err(kr) => reply.simple(kr, &[]),
                }
            } else if let Some(entry) = crate::vm::make_memory_entry(k, id, &req) {
                match entry {
                    Ok((port, size)) => reply.with_port(port, &size.to_le_bytes()),
                    Err(kr) => reply.simple(kr, &[]),
                }
            } else if let Some((kr, args)) = crate::process::task_routine(k, id, &req) {
                reply.simple(kr, &args);
            } else {
                let (kr, args) = crate::vm::routine(k, id, &req)?;
                reply.simple(kr, &args);
            }
        }
    }
    Some(write_reply(k, x, &reply.0))
}

/// Copy a reply the kernel made into the guest's receive buffer.
fn write_reply(k: &mut Kernel, x: &[u64; 8], reply: &[u8]) -> u64 {
    if (x[6] as u32 as usize) < reply.len()
        || k.space().copy_out(x[0], reply, Access::Write).is_err()
    {
        return u64::from(MACH_RCV_INVALID_DATA);
    }
    u64::from(MACH_MSG_SUCCESS)
}

/// A MIG reply the kernel makes, with its trailer.
struct Reply(Vec<u8>, u32, u32);

impl Reply {
    fn new(local: u32, id: u32) -> Self {
        Reply(Vec::new(), local, id + MIG_REPLY_ID_OFFSET)
    }

    fn header(&mut self, bits: u32, size: u32) {
        for v in [bits, size, 0, self.1, 0, self.2] {
            self.0.extend(v.to_le_bytes());
        }
    }

    /// A return code, then the routine's out arguments if it succeeded.
    fn simple(&mut self, kr: u32, args: &[u8]) {
        let args = if kr == crate::vm::KERN_SUCCESS {
            args
        } else {
            &[]
        };
        self.header(
            MACH_MSG_TYPE_PORT_SEND_ONCE << 8,
            MIG_REPLY_SIZE + args.len() as u32,
        );
        self.0.extend(NDR_RECORD);
        self.0.extend(kr.to_le_bytes());
        self.0.extend(args);
        self.0.extend(MIN_TRAILER);
    }

    /// One right of type `ty` moved to the caller, which its descriptor alone says.
    fn right(&mut self, port: u32, ty: u8) {
        self.port_header(HEADER_SIZE + BODY_SIZE + PORT_DESCRIPTOR_SIZE, port, ty);
        self.0.extend(MIN_TRAILER);
    }

    /// One send right moved to the caller, then the out arguments.
    fn with_port(&mut self, port: u32, args: &[u8]) {
        let size = HEADER_SIZE + BODY_SIZE + PORT_DESCRIPTOR_SIZE + NDR_RECORD.len() + args.len();
        self.port_header(size, port, MACH_MSG_TYPE_PORT_SEND);
        self.0.extend(NDR_RECORD);
        self.0.extend(args);
        self.0.extend(MIN_TRAILER);
    }

    /// The header and body of a message of `size` bytes with one port descriptor.
    fn port_header(&mut self, size: usize, port: u32, ty: u8) {
        self.header(
            MACH_MSGH_BITS_COMPLEX | MACH_MSG_TYPE_PORT_SEND_ONCE << 8,
            size as u32,
        );
        self.0.extend(1u32.to_le_bytes());
        self.0.extend(port.to_le_bytes());
        self.0.extend(0u32.to_le_bytes());
        self.0.extend(0u16.to_le_bytes());
        self.0.extend([ty, MACH_MSG_PORT_DESCRIPTOR]);
    }
}

/// Out-of-line regions copied out of guest memory for one outgoing message,
/// kept alive until the host has sent it, and the guest regions the message
/// asked to deallocate once it is sent.
#[derive(Default)]
struct Outgoing {
    regions: Vec<Vec<u8>>,
    release: Vec<(u64, u64)>,
}

/// Point the out-of-line descriptors of the outgoing message in `msg` at host
/// copies of their guest regions, and have the sender's task port name it to a
/// guest at `destination`.
fn prepare_send(
    k: &mut Kernel,
    destination: u32,
    msg: &mut [u8],
    out: &mut Outgoing,
) -> Result<(), u32> {
    if msg.len() < HEADER_SIZE || u32_at(msg, 0) & MACH_MSGH_BITS_COMPLEX == 0 {
        return Ok(());
    }
    let descs = descriptors(msg).ok_or(MACH_SEND_INVALID_MEMORY)?;
    for (at, ty) in descs {
        if ty == MACH_MSG_PORT_DESCRIPTOR {
            name_sender(k, destination, &mut msg[at..at + PORT_DESCRIPTOR_SIZE]);
        }
        if matches!(
            ty,
            MACH_MSG_PORT_DESCRIPTOR | MACH_MSG_GUARDED_PORT_DESCRIPTOR
        ) {
            continue;
        }
        let unit = ool_unit(ty).ok_or(MACH_SEND_INVALID_TYPE)?;
        let (addr, count) = (u64_at(msg, at), u64::from(u32_at(msg, at + OOL_SIZE)));
        let mut copy = vec![0u8; (count * unit) as usize];
        k.space()
            .copy_in(addr, &mut copy)
            .map_err(|_| MACH_SEND_INVALID_MEMORY)?;
        if msg[at + OOL_DEALLOCATE] != 0 {
            out.release.push((addr, copy.len() as u64));
            msg[at + OOL_DEALLOCATE] = 0;
        }
        msg[at..at + 8].copy_from_slice(&(copy.as_ptr() as u64).to_le_bytes());
        out.regions.push(copy);
    }
    Ok(())
}

/// Replace the caller's task port in port descriptor `desc` by the one that stands
/// for its process, if a guest receives the message.
fn name_sender(k: &Kernel, destination: u32, desc: &mut [u8]) {
    // SAFETY: reads a process-global constant.
    if u32_at(desc, 0) != unsafe { mach_task_self_ }
        || desc[DESCRIPTOR_DISPOSITION] != MACH_MSG_TYPE_COPY_SEND
    {
        return;
    }
    if let Some(port) = crate::task_port::for_message(k, destination) {
        desc[..4].copy_from_slice(&port.to_le_bytes());
        desc[DESCRIPTOR_DISPOSITION] = MACH_MSG_TYPE_MAKE_SEND;
    }
}

/// Offer the message in `data`, with trap arguments `x`, to the stub of a guest child.
fn offer(k: &Kernel, x: &[u64; 8], data: &[u8], aux: &[u8]) -> Outcome {
    let Some(relay) = k.process.relay.get() else {
        return Outcome::NotTaken;
    };
    relay.send(x, &Message::new(x, data, aux), || k.control.is_ending())
}

/// Hand the guest back the message it sent from `address`, which the host could not
/// deliver and returned in `msg`.
fn give_back(k: &mut Kernel, address: u64, msg: &mut [u8]) {
    let len = msg.len();
    // What cannot be copied out is lost to the guest, as it is in xnu.
    if finish_receive(k, msg, len).is_ok() {
        let _ = k.space().copy_out(address, msg, Access::Write);
    }
}

/// Receive into `buf` with the trap arguments `x`, which do not send, what may be a
/// message that the guest's stub passes on.
fn receive_from_anyone(
    x: &[u64; 8],
    buf: &mut [u8],
    stub: &[u32; crate::stub::AUDIT_TOKEN_WORDS],
) -> u32 {
    // The guest may have left those of an earlier send, which a plain receive ignores.
    let x = relay::receive_only(x);
    let mut aux = [0; relay::ORIGIN_SIZE];
    let mut vectors = [0; MACH_MSGV_MAX_COUNT * MSGV_SIZE];
    let rcv_size = x[6] as u32;
    let parts = [
        (buf.as_mut_ptr() as u64, rcv_size),
        (aux.as_mut_ptr() as u64, aux.len() as u32),
    ];
    for (vector, (address, size)) in vectors.chunks_mut(MSGV_SIZE).zip(parts) {
        vector[MSGV_DATA..MSGV_DATA + 8].copy_from_slice(&address.to_le_bytes());
        vector[MSGV_RCV_SIZE..MSGV_RCV_SIZE + 4].copy_from_slice(&size.to_le_bytes());
    }
    let priority = x[6] >> 32 << 32;
    // SAFETY: the vectors name two live buffers, each as long as they say.
    let kr = unsafe {
        mach_msg2_trap(
            vectors.as_mut_ptr(),
            x[1] | MACH64_MSG_VECTOR,
            x[2],
            x[3],
            x[4],
            x[5],
            priority | MACH_MSGV_MAX_COUNT as u64,
            x[7],
        )
    } as u32;
    if kr == MACH_MSG_SUCCESS {
        relay::restore_sender(buf, &aux, stub);
    }
    kr
}

/// Move the out-of-line regions of the message the host received into `msg`
/// into guest memory, and return the bytes to copy out: header, body and trailer.
fn finish_receive(k: &mut Kernel, msg: &mut [u8], rcv_size: usize) -> Result<usize, u32> {
    let msgh_size = u32_at(msg, 4) as usize;
    if u32_at(msg, 0) & MACH_MSGH_BITS_COMPLEX != 0 {
        let descs = descriptors(&msg[..msgh_size.min(msg.len())]).ok_or(MACH_RCV_INVALID_DATA)?;
        for (at, ty) in descs {
            let Some(unit) = ool_unit(ty) else { continue };
            let (host, count) = (u64_at(msg, at), u64::from(u32_at(msg, at + OOL_SIZE)));
            let size = count * unit;
            let guest = if size == 0 {
                0
            } else {
                receive_region(k, host, size).ok_or(MACH_RCV_INVALID_DATA)?
            };
            msg[at..at + 8].copy_from_slice(&guest.to_le_bytes());
        }
    }
    let trailer = msg
        .get(msgh_size + TRAILER_SIZE_FIELD..msgh_size + TRAILER_SIZE_FIELD + 4)
        .map_or(0, |t| u32_at(t, 0) as usize);
    Ok((msgh_size + trailer).min(rcv_size).min(msg.len()))
}

/// Service `mach_msg2_trap`, returning its `mach_msg_return_t`.
pub fn trap(k: &mut Kernel, x: &[u64; 8]) -> u64 {
    if let Some(kr) = kernel_routine(k, x) {
        return kr;
    }
    if x[1] & MACH64_MSG_VECTOR != 0 {
        return vector_trap(k, x);
    }
    let data = x[0];
    let options = x[1];
    let send_size = (x[2] >> 32) as u32;
    let rcv_size = x[6] as u32;
    let mut sending = options & MACH_SEND_MSG != 0;
    let receiving = options & MACH_RCV_MSG != 0;

    let len =
        (if sending { send_size } else { 0 }).max(if receiving { rcv_size } else { 0 }) as usize;
    let mut buf = vec![0u8; len.max(HEADER_SIZE)];
    let mut outgoing = Outgoing::default();
    if sending {
        let msg = &mut buf[..send_size as usize];
        if k.space().copy_in(data, msg).is_err() {
            return u64::from(MACH_SEND_INVALID_MEMORY);
        }
        if let Err(kr) = prepare_send(k, x[3] as u32, msg, &mut outgoing) {
            return u64::from(kr);
        }
    }
    let mut x = *x;
    if sending {
        let msg = &mut buf[..send_size as usize];
        match offer(k, &x, msg, &[]) {
            Outcome::NotTaken => {}
            Outcome::Sent => {
                sent(k, std::mem::take(&mut outgoing), true, MACH_MSG_SUCCESS);
                if !receiving {
                    return u64::from(MACH_MSG_SUCCESS);
                }
                x = relay::receive_only(&x);
                sending = false;
            }
            Outcome::Failed(kr) => return u64::from(kr),
            Outcome::Refused(kr, mut message) => {
                sent(k, outgoing, true, kr);
                give_back(k, data, &mut message.data);
                return u64::from(kr);
            }
        }
    }
    let id = (x[4] >> 32) as u32;
    let bounce = if sending {
        crate::iokit::prepare(k, id, &mut buf[..send_size as usize])
    } else {
        None
    };
    let opening = if sending {
        crate::iokit::watch_connections(id, x[3] as u32)
    } else {
        None
    };

    let kr = match crate::process::child_audit_token(k) {
        Some(stub) if receiving && !sending => receive_from_anyone(&x, &mut buf, &stub),
        // The header travels in registers, so only the buffer address changes.
        // SAFETY: `buf` holds `len` bytes, at least both sizes passed.
        _ => unsafe {
            mach_msg2_trap(buf.as_mut_ptr(), x[1], x[2], x[3], x[4], x[5], x[6], x[7]) as u32
        },
    };
    sent(k, outgoing, sending, kr);
    if sending && relay::returns_message(kr) {
        give_back(k, data, &mut buf[..send_size as usize]);
        return u64::from(kr);
    }
    // A driver may have mapped memory where it freed memory still in stage
    // 2, and the reply is how the guest would learn the address.
    if sending && crate::iokit::is_iokit(id) && !is_send_error(kr) {
        if receiving && kr == MACH_MSG_SUCCESS {
            let size = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;
            crate::watch::check_addresses_in(&buf[..size.min(buf.len())]);
        }
        for output in bounce.iter().flat_map(|b| b.outputs()) {
            crate::watch::check_addresses_in(output);
        }
        crate::vm::retire_stale_host_now(k);
    }
    if let Some(bounce) = bounce
        && !is_send_error(kr)
    {
        bounce.finish(k);
    }
    if receiving && kr == MACH_RCV_TOO_LARGE && options & MACH_RCV_LARGE != 0 {
        // The message stays queued; the header tells the caller its size.
        if k.space()
            .copy_out(data, &buf[..HEADER_SIZE], Access::Write)
            .is_err()
        {
            return u64::from(MACH_RCV_INVALID_DATA);
        }
        return u64::from(kr);
    }
    if !receiving || kr != MACH_MSG_SUCCESS {
        return u64::from(kr);
    }
    let total = match finish_receive(k, &mut buf, rcv_size as usize) {
        Ok(total) => total,
        Err(kr) => return u64::from(kr),
    };
    if let Some(opening) = opening {
        opening.finish(&buf[..total]);
    }
    if k.space()
        .copy_out(data, &buf[..total], Access::Write)
        .is_err()
    {
        return u64::from(MACH_RCV_INVALID_DATA);
    }
    u64::from(MACH_MSG_SUCCESS)
}

/// Whether `kr` says the message was not sent (`MACH_SEND_*`); receive
/// errors come after a successful send.
fn is_send_error(kr: u32) -> bool {
    const MACH_SEND_ERROR_BASE: u32 = 0x1000_0000;
    const MACH_RCV_ERROR_BASE: u32 = 0x1000_4000;
    (MACH_SEND_ERROR_BASE..MACH_RCV_ERROR_BASE).contains(&kr)
}

/// Release what a sent message asked to deallocate, once the host took it. One it
/// returned has new copies.
fn sent(k: &mut Kernel, outgoing: Outgoing, sending: bool, kr: u32) {
    let Outgoing { regions, release } = outgoing;
    drop(regions);
    if sending && (kr == MACH_MSG_SUCCESS || relay::returns_message(kr)) {
        for (addr, size) in release {
            k.space().unmap(addr, size);
        }
    }
}

/// `mach_msg_vector_t`: data, receive address, send size, receive size.
pub(crate) const MSGV_SIZE: usize = 24;
pub(crate) const MSGV_DATA: usize = 0;
const MSGV_RCV_ADDR: usize = 8;
pub(crate) const MSGV_SEND_SIZE: usize = 16;
const MSGV_RCV_SIZE: usize = 20;
/// `MACH_MSGV_MAX_COUNT`: the message and its auxiliary data.
const MACH_MSGV_MAX_COUNT: usize = 2;
const MACH_MSGV_IDX_MSG: usize = 0;
/// `mach_msg_aux_header_t.msgdh_size` opens the auxiliary data.
const AUX_SIZE_FIELD: usize = 0;

/// The vector form of `mach_msg2_trap`: `data` is an array of
/// `mach_msg_vector_t`, and the send and receive sizes are vector counts.
fn vector_trap(k: &mut Kernel, x: &[u64; 8]) -> u64 {
    let options = x[1];
    let mut sending = options & MACH_SEND_MSG != 0;
    let receiving = options & MACH_RCV_MSG != 0;
    let send_count = if sending { (x[2] >> 32) as usize } else { 0 };
    let rcv_count = if receiving { x[6] as u32 as usize } else { 0 };
    let count = send_count.max(rcv_count);
    if count == 0 || count > MACH_MSGV_MAX_COUNT {
        return u64::from(if sending {
            MACH_SEND_INVALID_DATA
        } else {
            MACH_RCV_INVALID_DATA
        });
    }
    let mut vectors = vec![0u8; count * MSGV_SIZE];
    if k.space().copy_in(x[0], &mut vectors).is_err() {
        return u64::from(MACH_SEND_INVALID_MEMORY);
    }
    let field = |v: &[u8], i: usize, o: usize| -> u64 {
        if o >= MSGV_SEND_SIZE {
            u64::from(u32_at(v, i * MSGV_SIZE + o))
        } else {
            u64_at(v, i * MSGV_SIZE + o)
        }
    };
    let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(count);
    let mut outgoing = Outgoing::default();
    let mut host_vectors = vectors.clone();
    for i in 0..count {
        let send = if i < send_count {
            field(&vectors, i, MSGV_SEND_SIZE)
        } else {
            0
        };
        let rcv = if i < rcv_count {
            field(&vectors, i, MSGV_RCV_SIZE)
        } else {
            0
        };
        let len = send.max(rcv) as usize;
        if len > MAX_MESSAGE {
            return u64::from(MACH_SEND_INVALID_MEMORY);
        }
        let mut buf = vec![0u8; len.max(HEADER_SIZE)];
        if send != 0 {
            let msg = &mut buf[..send as usize];
            if k.space()
                .copy_in(field(&vectors, i, MSGV_DATA), msg)
                .is_err()
            {
                return u64::from(MACH_SEND_INVALID_MEMORY);
            }
            if i == MACH_MSGV_IDX_MSG
                && let Err(kr) = prepare_send(k, x[3] as u32, msg, &mut outgoing)
            {
                return u64::from(kr);
            }
        }
        let host = buf.as_mut_ptr() as u64;
        let at = i * MSGV_SIZE;
        host_vectors[at + MSGV_DATA..at + MSGV_DATA + 8].copy_from_slice(&host.to_le_bytes());
        // Send and receive share one buffer: the send is copied in first.
        let rcv_addr = if field(&vectors, i, MSGV_RCV_ADDR) != 0 {
            host
        } else {
            0
        };
        host_vectors[at + MSGV_RCV_ADDR..at + MSGV_RCV_ADDR + 8]
            .copy_from_slice(&rcv_addr.to_le_bytes());
        buffers.push(buf);
    }
    let mut arguments = *x;
    if sending {
        let size = |i| field(&vectors, i, MSGV_SEND_SIZE) as usize;
        let aux = match send_count {
            MACH_MSGV_MAX_COUNT => buffers[1][..size(1)].to_vec(),
            _ => Vec::new(),
        };
        let msg = &mut buffers[MACH_MSGV_IDX_MSG][..size(MACH_MSGV_IDX_MSG)];
        match offer(k, x, msg, &aux) {
            Outcome::NotTaken => {}
            Outcome::Sent => {
                sent(k, std::mem::take(&mut outgoing), true, MACH_MSG_SUCCESS);
                if !receiving {
                    return u64::from(MACH_MSG_SUCCESS);
                }
                arguments = relay::receive_only(x);
                sending = false;
            }
            Outcome::Failed(kr) => return u64::from(kr),
            Outcome::Refused(kr, mut message) => {
                sent(k, outgoing, true, kr);
                let address = field(&vectors, MACH_MSGV_IDX_MSG, MSGV_DATA);
                give_back(k, address, &mut message.data);
                return u64::from(kr);
            }
        }
    }
    let stub = crate::process::child_audit_token(k).filter(|_| receiving);
    if stub.is_some() && count == 1 {
        // The stub says who sent a message in the part the guest leaves out.
        let mut aux = vec![0; relay::ORIGIN_SIZE];
        let mut vector = [0; MSGV_SIZE];
        vector[MSGV_DATA..MSGV_DATA + 8].copy_from_slice(&(aux.as_mut_ptr() as u64).to_le_bytes());
        vector[MSGV_RCV_SIZE..].copy_from_slice(&(aux.len() as u32).to_le_bytes());
        host_vectors.extend(vector);
        buffers.push(aux);
        arguments[6] += 1;
    }
    // SAFETY: every vector names a live buffer of at least its sizes.
    let kr = unsafe {
        mach_msg2_trap(
            host_vectors.as_mut_ptr(),
            arguments[1],
            arguments[2],
            arguments[3],
            arguments[4],
            arguments[5],
            arguments[6],
            arguments[7],
        )
    } as u32;
    sent(k, outgoing, sending, kr);
    if sending && relay::returns_message(kr) {
        let size = field(&vectors, MACH_MSGV_IDX_MSG, MSGV_SEND_SIZE) as usize;
        let address = field(&vectors, MACH_MSGV_IDX_MSG, MSGV_DATA);
        give_back(k, address, &mut buffers[MACH_MSGV_IDX_MSG][..size]);
        return u64::from(kr);
    }
    if !receiving || (kr != MACH_MSG_SUCCESS && kr != MACH_RCV_TOO_LARGE) {
        return u64::from(kr);
    }
    if kr == MACH_MSG_SUCCESS
        && let Some(stub) = stub
        && let [msg, aux, ..] = &mut buffers[..]
        && relay::restore_sender(msg, aux, &stub)
    {
        // The guest is to see no auxiliary data.
        aux.fill(0);
        let size = MSGV_SIZE + MSGV_RCV_SIZE;
        host_vectors[size..size + 4].fill(0);
    }
    // The kernel reports received sizes in the vectors.
    for i in 0..count {
        let at = i * MSGV_SIZE + MSGV_RCV_SIZE;
        vectors[at..at + 4].copy_from_slice(&host_vectors[at..at + 4]);
    }
    if k.space().copy_out(x[0], &vectors, Access::Write).is_err() {
        return u64::from(MACH_RCV_INVALID_DATA);
    }
    for (i, buf) in buffers.iter_mut().enumerate().take(rcv_count) {
        let to = match field(&vectors, i, MSGV_RCV_ADDR) {
            0 => field(&vectors, i, MSGV_DATA),
            addr => addr,
        };
        let cap = buf.len();
        let total = if kr == MACH_RCV_TOO_LARGE {
            HEADER_SIZE.min(buf.len())
        } else if i == MACH_MSGV_IDX_MSG {
            match finish_receive(k, buf, cap) {
                Ok(total) => total,
                Err(kr) => return u64::from(kr),
            }
        } else {
            (u32_at(buf, AUX_SIZE_FIELD) as usize).min(cap)
        };
        if total != 0
            && k.space()
                .copy_out(to, &buf[..total], Access::Write)
                .is_err()
        {
            return u64::from(MACH_RCV_INVALID_DATA);
        }
        if kr == MACH_RCV_TOO_LARGE {
            break;
        }
    }
    u64::from(kr)
}

/// Copy an out-of-line region the host kernel mapped at `host` into a new
/// guest mapping, and release the host's.
fn receive_region(k: &mut Kernel, host: u64, size: u64) -> Option<u64> {
    let mapped = size.next_multiple_of(crate::arm::USER_PAGE_SIZE);
    // SAFETY: the host kernel mapped `size` readable bytes at `host` for this message.
    let bytes = unsafe { core::slice::from_raw_parts(host as *const u8, size as usize) };
    // One lock from choosing the range to filling it: another thread
    // receiving at the same time would otherwise be handed the same range.
    let guest = {
        let mut space = k.space();
        let guest = space.find_free(mapped, page_size(), ANYWHERE_MIN);
        guest.filter(|&guest| {
            space.insert(guest, mapped, Prot::RW, Backing::Anon);
            let ok = space.copy_out(guest, bytes, Access::Load).is_ok();
            if !ok {
                space.unmap(guest, mapped);
            }
            ok
        })
    };
    // SAFETY: the region was handed to this process by the message and is ours to free.
    unsafe { mach_vm_deallocate(mach_task_self_, host, size) };
    guest
}
