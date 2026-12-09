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

use crate::arm::PAGE_SIZE;
use crate::kernel::Kernel;
use crate::space::{ANYWHERE_MIN, Access, Backing};

/// `MACH64_MSG_VECTOR`: `data` is an array of message vectors, not a message.
const MACH64_MSG_VECTOR: u64 = 1 << 32;
const MACH_SEND_MSG: u64 = 0x1;
const MACH_RCV_MSG: u64 = 0x2;
pub const MACH_RCV_LARGE: u64 = 0x4;
pub const MACH_RCV_TIMEOUT: u64 = 0x100;
pub const MACH_RCV_TOO_LARGE: u32 = 0x1000_4004;

const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const HEADER_SIZE: usize = 24;
const BODY_SIZE: usize = 4;
/// `mach_msg_type_descriptor_t.type` is the last byte of each descriptor's second word.
const DESCRIPTOR_TYPE: usize = 11;
const MACH_MSG_PORT_DESCRIPTOR: u8 = 0;
const MACH_MSG_OOL_DESCRIPTOR: u8 = 1;
const MACH_MSG_OOL_PORTS_DESCRIPTOR: u8 = 2;
const MACH_MSG_OOL_VOLATILE_DESCRIPTOR: u8 = 3;
const MACH_MSG_GUARDED_PORT_DESCRIPTOR: u8 = 4;
const PORT_DESCRIPTOR_SIZE: usize = 12;
const DESCRIPTOR_SIZE: usize = 16;
/// Out-of-line descriptor fields (64-bit layout).
const OOL_DEALLOCATE: usize = 8;
const OOL_SIZE: usize = 12;
/// `mach_msg_trailer_t.msgh_trailer_size`, just past `msgh_size`.
const TRAILER_SIZE_FIELD: usize = 4;

const MACH_SEND_INVALID_MEMORY: u32 = 0x1000_000c;
const MACH_SEND_INVALID_TYPE: u32 = 0x1000_000f;
const MACH_RCV_INVALID_DATA: u32 = 0x1000_4008;
const MACH_MSG_SUCCESS: u32 = 0;

unsafe extern "C" {
    fn mach_msg2_trap(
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
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// The byte range of each descriptor in a complex message, with its type.
fn descriptors(msg: &[u8]) -> Option<Vec<(usize, u8)>> {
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
fn ool_unit(ty: u8) -> Option<u64> {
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
/// A MIG reply's id is the request's plus this.
const MIG_REPLY_ID_OFFSET: u32 = 100;
/// `MACH_MSG_TYPE_PORT_SEND_ONCE`, as a received reply's local disposition.
const MACH_MSG_TYPE_PORT_SEND_ONCE: u32 = 18;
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
    // SAFETY: reads a process-global constant.
    if remote != unsafe { mach_task_self_ } {
        return None;
    }
    match id {
        // FIXME (ACCURACY): ranges are accepted and never enforced. With one
        // vCPU no thread can be interrupted inside a range, so this only
        // becomes wrong once guest threads run concurrently.
        TASK_RESTARTABLE_RANGES_REGISTER | TASK_RESTARTABLE_RANGES_SYNCHRONIZE => {}
        _ => return None,
    }
    let mut reply = Vec::with_capacity(MIG_REPLY_SIZE as usize + MIN_TRAILER.len());
    for v in [
        MACH_MSG_TYPE_PORT_SEND_ONCE << 8,
        MIG_REPLY_SIZE,
        0,
        local,
        0,
        id + MIG_REPLY_ID_OFFSET,
    ] {
        reply.extend(v.to_le_bytes());
    }
    reply.extend(NDR_RECORD);
    reply.extend(0u32.to_le_bytes());
    reply.extend(MIN_TRAILER);
    if (x[6] as u32 as usize) < reply.len()
        || k.space().copy_out(x[0], &reply, Access::Write).is_err()
    {
        return Some(u64::from(MACH_RCV_INVALID_DATA));
    }
    Some(u64::from(MACH_MSG_SUCCESS))
}

/// Service `mach_msg2_trap`, returning its `mach_msg_return_t`.
pub fn trap(k: &mut Kernel, x: &[u64; 8]) -> u64 {
    if let Some(kr) = kernel_routine(k, x) {
        return kr;
    }
    let data = x[0];
    let options = x[1];
    let (bits, send_size) = (x[2] as u32, (x[2] >> 32) as u32);
    let rcv_size = x[6] as u32;

    if options & MACH64_MSG_VECTOR != 0 {
        eprintln!("[hv] unimplemented mach_msg2 vector form");
        return u64::from(MACH_SEND_INVALID_TYPE);
    }
    let sending = options & MACH_SEND_MSG != 0;
    let receiving = options & MACH_RCV_MSG != 0;

    let len =
        (if sending { send_size } else { 0 }).max(if receiving { rcv_size } else { 0 }) as usize;
    let mut buf = vec![0u8; len.max(HEADER_SIZE)];
    // Keeps outgoing out-of-line copies alive until the host has sent them.
    let mut outgoing: Vec<Vec<u8>> = Vec::new();
    let mut release = Vec::new();
    if sending {
        if k.space()
            .copy_in(data, &mut buf[..send_size as usize])
            .is_err()
        {
            return u64::from(MACH_SEND_INVALID_MEMORY);
        }
        if bits & MACH_MSGH_BITS_COMPLEX != 0 {
            let Some(descs) = descriptors(&buf[..send_size as usize]) else {
                return u64::from(MACH_SEND_INVALID_MEMORY);
            };
            for (at, ty) in descs {
                match ty {
                    MACH_MSG_PORT_DESCRIPTOR | MACH_MSG_GUARDED_PORT_DESCRIPTOR => {}
                    _ => {
                        let Some(unit) = ool_unit(ty) else {
                            return u64::from(MACH_SEND_INVALID_TYPE);
                        };
                        let (addr, count) =
                            (u64_at(&buf, at), u64::from(u32_at(&buf, at + OOL_SIZE)));
                        let mut copy = vec![0u8; (count * unit) as usize];
                        if k.space().copy_in(addr, &mut copy).is_err() {
                            return u64::from(MACH_SEND_INVALID_MEMORY);
                        }
                        if buf[at + OOL_DEALLOCATE] != 0 {
                            release.push((addr, copy.len() as u64));
                            buf[at + OOL_DEALLOCATE] = 0;
                        }
                        buf[at..at + 8].copy_from_slice(&(copy.as_ptr() as u64).to_le_bytes());
                        outgoing.push(copy);
                    }
                }
            }
        }
    }

    // The header travels in registers, so only the buffer address changes.
    // SAFETY: `buf` holds `len` bytes, at least both sizes passed.
    let kr = unsafe {
        mach_msg2_trap(
            buf.as_mut_ptr(),
            options,
            x[2],
            x[3],
            x[4],
            x[5],
            x[6],
            x[7],
        )
    } as u32;
    drop(outgoing);
    if sending && kr == MACH_MSG_SUCCESS {
        for (addr, size) in release {
            k.space().unmap(addr, size);
        }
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

    let msgh_size = u32_at(&buf, 4) as usize;
    if u32_at(&buf, 0) & MACH_MSGH_BITS_COMPLEX != 0 {
        let Some(descs) = descriptors(&buf[..msgh_size.min(buf.len())]) else {
            return u64::from(MACH_RCV_INVALID_DATA);
        };
        for (at, ty) in descs {
            let Some(unit) = ool_unit(ty) else { continue };
            let (host, count) = (u64_at(&buf, at), u64::from(u32_at(&buf, at + OOL_SIZE)));
            let size = count * unit;
            let guest = if size == 0 {
                0
            } else {
                match receive_region(k, host, size) {
                    Some(g) => g,
                    None => return u64::from(MACH_RCV_INVALID_DATA),
                }
            };
            buf[at..at + 8].copy_from_slice(&guest.to_le_bytes());
        }
    }
    let trailer = buf
        .get(msgh_size + TRAILER_SIZE_FIELD..msgh_size + TRAILER_SIZE_FIELD + 4)
        .map_or(0, |t| u32_at(t, 0) as usize);
    let total = (msgh_size + trailer).min(rcv_size as usize).min(buf.len());
    if k.space()
        .copy_out(data, &buf[..total], Access::Write)
        .is_err()
    {
        return u64::from(MACH_RCV_INVALID_DATA);
    }
    u64::from(MACH_MSG_SUCCESS)
}

/// Copy an out-of-line region the host kernel mapped at `host` into a new
/// guest mapping, and release the host's.
fn receive_region(k: &mut Kernel, host: u64, size: u64) -> Option<u64> {
    let mapped = size.next_multiple_of(crate::arm::USER_PAGE_SIZE);
    let guest = k.space().find_free(mapped, PAGE_SIZE, ANYWHERE_MIN)?;
    k.space().insert(guest, mapped, Prot::RW, Backing::Anon);
    // SAFETY: the host kernel mapped `size` readable bytes at `host` for this message.
    let bytes = unsafe { core::slice::from_raw_parts(host as *const u8, size as usize) };
    let ok = k.space().copy_out(guest, bytes, Access::Load).is_ok();
    // SAFETY: the region was handed to this process by the message and is ours to free.
    unsafe { mach_vm_deallocate(mach_task_self_, host, size) };
    ok.then_some(guest)
}
