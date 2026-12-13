//! `kevent_qos`, and the workqueue kqueue that delivers events to
//! libdispatch's workqueue threads.
//!
//! The guest's workqueue kqueue is a private host kqueue: forwarding with
//! `KEVENT_FLAG_WORKQ` would reach the host process's own workqueue and wake
//! host threads instead of guest ones. A watcher thread collects its events
//! into per-QoS buckets, as xnu's `kqworkq` keeps them, and asks the
//! workqueue for one servicing thread per non-empty bucket. Knotes registered
//! without a QoS, or with the event manager flag, go to the manager bucket.
//!
//! Mach messages are received when their event is delivered to a servicing
//! thread, into that thread's kevent data buffer, through the same path as
//! `mach_msg2_trap`, so out-of-line memory lands in guest memory.

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Mutex};

use crate::kernel::{Kernel, Process};
use crate::mach_msg::{MACH_RCV_LARGE, MACH_RCV_TIMEOUT, MACH_RCV_TOO_LARGE};
use crate::syscall::{Args, SysResult, copy_in, copy_out};

/// `sizeof(struct kevent_qos_s)` and its fields.
pub const KEVENT_QOS_SIZE: usize = 72;
pub(crate) const KEV_IDENT: usize = 0;
pub(crate) const KEV_FILTER: usize = 8;
pub(crate) const KEV_FLAGS: usize = 10;
pub(crate) const KEV_QOS: usize = 12;
pub(crate) const KEV_UDATA: usize = 16;
pub(crate) const KEV_FFLAGS: usize = 24;
pub(crate) const KEV_DATA: usize = 32;
pub(crate) const KEV_EXT: usize = 40;

pub(crate) const KEVENT_FLAG_IMMEDIATE: u32 = 0x1;
pub(crate) const KEVENT_FLAG_ERROR_EVENTS: u32 = 0x2;
const KEVENT_FLAG_STACK_EVENTS: u32 = 0x4;
const KEVENT_FLAG_STACK_DATA: u32 = 0x8;
const KEVENT_FLAG_WORKQ: u32 = 0x20;
/// The flags whose meaning does not depend on the kqueue or on a data buffer.
const KEVENT_FLAGS_FORWARDED: u32 = KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS;

pub(crate) const EV_ADD: u16 = 0x0001;
pub(crate) const EV_DELETE: u16 = 0x0002;
pub(crate) const EV_ENABLE: u16 = 0x0004;
pub(crate) const EV_DISABLE: u16 = 0x0008;
pub(crate) const EV_ONESHOT: u16 = 0x0010;
pub(crate) const EV_CLEAR: u16 = 0x0020;
pub(crate) const EV_UDATA_SPECIFIC: u16 = 0x0100;
pub(crate) const EV_ERROR: u16 = 0x4000;
pub(crate) const EV_DISPATCH2: u16 = 0x0180;

pub(crate) const EVFILT_MACHPORT: i16 = -8;
pub(crate) const EVFILT_WORKLOOP: i16 = -17;
/// `MACH_RCV_MSG` in an `EVFILT_MACHPORT` registration: receive the message
/// when the event is delivered.
pub(crate) const MACH_RCV_MSG: u32 = 0x2;

/// `pthread_priority_t` QoS bits (see `workq`), and the manager bucket.
const PTHREAD_PRIORITY_QOS_CLASS_SHIFT: u32 = 8;
const PTHREAD_PRIORITY_QOS_CLASS_MASK: u64 = 0x003f_ff00;
pub const MANAGER_BUCKET: usize = 0;
/// The manager plus one bucket per `thread_qos_t` from maintenance to user interactive.
const BUCKETS: usize = 7;

/// The most events a workqueue thread is handed at once (`WQ_KEVENT_LIST_LEN`).
pub const WQ_KEVENT_LIST_LEN: usize = 16;
/// `WQ_KEVENT_DATA_SIZE`: the data buffer just below the event list.
pub const WQ_KEVENT_DATA_SIZE: u64 = 32 * 1024;
/// Cap on one call's bounce buffer.
pub(crate) const MAX_EVENTS: usize = 1024;
/// Received messages are placed 8-byte aligned, as mach_msg buffers are.
const MESSAGE_ALIGN: u64 = 8;
/// `mach_msg_trailer_t.msgh_trailer_size` follows the message.
const TRAILER_SIZE_FIELD: u64 = 4;

unsafe extern "C" {
    fn kevent_qos(
        kq: i32,
        changelist: *const u8,
        nchanges: i32,
        eventlist: *mut u8,
        nevents: i32,
        data_out: *mut u8,
        data_available: *mut usize,
        flags: u32,
    ) -> i32;
}

pub(crate) type Event = [u8; KEVENT_QOS_SIZE];

pub(crate) fn u16_at(e: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([e[o], e[o + 1]])
}
pub(crate) fn u32_at(e: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(e[o..o + 4].try_into().unwrap())
}
pub(crate) fn u64_at(e: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(e[o..o + 8].try_into().unwrap())
}
pub(crate) fn put(e: &mut [u8], o: usize, bytes: &[u8]) {
    e[o..o + bytes.len()].copy_from_slice(bytes);
}

/// Identifies a knote: ident and filter, plus udata when it is part of the identity.
fn knote_key(e: &[u8]) -> (u64, i16, u64) {
    let udata = if u16_at(e, KEV_FLAGS) & EV_UDATA_SPECIFIC != 0 {
        u64_at(e, KEV_UDATA)
    } else {
        0
    };
    (u64_at(e, KEV_IDENT), u16_at(e, KEV_FILTER) as i16, udata)
}

/// The bucket a knote registered with priority `pp` is serviced in
/// (xnu's `knote_reset_priority`: no QoS means the manager).
fn bucket_of(pp: u64) -> usize {
    let bits = (pp & PTHREAD_PRIORITY_QOS_CLASS_MASK) >> PTHREAD_PRIORITY_QOS_CLASS_SHIFT;
    if bits == 0 {
        MANAGER_BUCKET
    } else {
        bits.trailing_zeros() as usize + 1
    }
}

#[derive(Clone, Copy)]
struct Knote {
    /// The priority it was registered with, reported back in delivered events.
    qos: u32,
    /// `EVFILT_MACHPORT` receive options, when it receives on delivery.
    receive: Option<u32>,
}

#[derive(Default)]
struct Bucket {
    /// Fired events, with the knote each fired for, kept even if the
    /// knote is gone by delivery (oneshot, or deleted meanwhile).
    events: VecDeque<(Event, Option<Knote>)>,
    /// A workqueue thread is bound to it, or requested.
    servicing: bool,
}

/// The guest's workqueue kqueue.
pub struct WorkqKqueue {
    fd: OwnedFd,
    state: Mutex<KqState>,
}

#[derive(Default)]
struct KqState {
    knotes: HashMap<(u64, i16, u64), Knote>,
    buckets: [Bucket; BUCKETS],
}

/// Make a kevent_qos call on a host kqueue with host buffers.
pub(crate) fn host_kevent(
    kq: i32,
    changes: &[u8],
    events: &mut [u8],
    flags: u32,
) -> Result<usize, i32> {
    // SAFETY: both buffers are whole kevent_qos_s arrays of the counts passed,
    // and no data buffer is offered.
    let n = unsafe {
        kevent_qos(
            kq,
            changes.as_ptr(),
            (changes.len() / KEVENT_QOS_SIZE) as i32,
            events.as_mut_ptr(),
            (events.len() / KEVENT_QOS_SIZE) as i32,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            flags,
        )
    };
    if n < 0 {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    } else {
        Ok(n as usize)
    }
}

/// Refuse registrations this kernel cannot honour on a plain kqueue.
fn check_changes(changes: &[u8], workq: bool) -> Result<(), i32> {
    for c in changes.chunks(KEVENT_QOS_SIZE) {
        let filter = u16_at(c, KEV_FILTER) as i16;
        if filter == EVFILT_MACHPORT && !workq && u32_at(c, KEV_FFLAGS) & MACH_RCV_MSG != 0 {
            // The host would receive into a buffer named by a guest address.
            eprintln!("[hv] unimplemented EVFILT_MACHPORT receive on a plain kqueue");
            return Err(libc::ENOTSUP);
        }
        if filter == EVFILT_WORKLOOP {
            eprintln!("[hv] unimplemented EVFILT_WORKLOOP");
            return Err(libc::ENOTSUP);
        }
        if u64_at(c, KEV_EXT) != 0 && filter == EVFILT_MACHPORT {
            eprintln!("[hv] unimplemented EVFILT_MACHPORT receive into a caller's buffer");
            return Err(libc::ENOTSUP);
        }
    }
    Ok(())
}

impl WorkqKqueue {
    /// Record each change's knote and register it on the host kqueue, which
    /// only reports that a port has a message: the receive happens at delivery.
    fn register(&self, changes: &[u8], events: &mut [u8], flags: u32) -> Result<usize, i32> {
        let mut host_changes = changes.to_vec();
        {
            let mut state = self.state.lock().unwrap();
            for c in host_changes.chunks_mut(KEVENT_QOS_SIZE) {
                let key = knote_key(c);
                if u16_at(c, KEV_FLAGS) & EV_DELETE != 0 {
                    state.knotes.remove(&key);
                    continue;
                }
                let receive = (key.1 == EVFILT_MACHPORT
                    && u32_at(c, KEV_FFLAGS) & MACH_RCV_MSG != 0)
                    .then(|| u32_at(c, KEV_FFLAGS));
                state.knotes.insert(
                    key,
                    Knote {
                        qos: u32_at(c, KEV_QOS),
                        receive,
                    },
                );
                if receive.is_some() {
                    put(c, KEV_FFLAGS, &0u32.to_le_bytes());
                }
            }
        }
        host_kevent(self.fd.as_raw_fd(), &host_changes, events, flags)
    }

    /// Sort events into their buckets; returns the buckets that now need a thread.
    fn queue(&self, events: &[u8]) -> Vec<usize> {
        let mut state = self.state.lock().unwrap();
        let mut wake = Vec::new();
        for e in events.chunks(KEVENT_QOS_SIZE) {
            let key = knote_key(e);
            let flags = u16_at(e, KEV_FLAGS);
            let knote = state.knotes.get(&key).copied();
            let bucket = knote.map_or(MANAGER_BUCKET, |k| bucket_of(u64::from(k.qos)));
            if flags & EV_ONESHOT != 0 && flags & EV_DISPATCH2 != EV_DISPATCH2 {
                // Firing drops a oneshot knote.
                state.knotes.remove(&key);
            }
            let b = &mut state.buckets[bucket];
            b.events.push_back((e.try_into().unwrap(), knote));
            if !b.servicing {
                b.servicing = true;
                wake.push(bucket);
            }
        }
        wake
    }
}

/// `kevent_qos(kq, changelist, nchanges, eventlist, nevents, data_out, data_available, flags)`.
pub(crate) fn kevent_qos_call(k: &mut Kernel, a: &Args) -> SysResult {
    let (kq, flags) = (a.int(0), a.x[7] as u32);
    let (nchanges, nevents) = (a.x[2] as usize, a.x[4] as usize);
    if a.x[5] != 0 || flags & (KEVENT_FLAG_STACK_EVENTS | KEVENT_FLAG_STACK_DATA) != 0 {
        eprintln!("[hv] unimplemented kevent_qos data buffer or stack flags {flags:#x}");
        return Err(libc::ENOTSUP);
    }
    if flags & !(KEVENT_FLAGS_FORWARDED | KEVENT_FLAG_WORKQ) != 0 {
        eprintln!("[hv] unimplemented kevent_qos flags {flags:#x}");
        return Err(libc::ENOTSUP);
    }
    if nchanges > MAX_EVENTS || nevents > MAX_EVENTS {
        return Err(libc::EINVAL);
    }
    let workq = flags & KEVENT_FLAG_WORKQ != 0;
    let mut changes = copy_in(k, a.x[1], nchanges * KEVENT_QOS_SIZE)?;
    check_changes(&changes, workq)?;
    let _files = k
        .process
        .fds
        .lock()
        .unwrap()
        .knotes_to_host(&mut changes, KEVENT_QOS_SIZE)?;
    let mut events = vec![0u8; nevents * KEVENT_QOS_SIZE];
    let forwarded = flags & KEVENT_FLAGS_FORWARDED;
    let n = if workq {
        if kq != -1 || nevents != 0 && flags & KEVENT_FLAG_ERROR_EVENTS == 0 {
            // Only errors come back to a registering thread; events go to the workqueue.
            eprintln!("[hv] unimplemented workqueue kevent_qos that waits for events");
            return Err(libc::ENOTSUP);
        }
        workq_kqueue(&k.process)?.register(&changes, &mut events, forwarded)?
    } else {
        crate::workq::blocking(k, |_| host_kevent(kq, &changes, &mut events, forwarded))?
    };
    let events = &mut events[..n * KEVENT_QOS_SIZE];
    k.process
        .fds
        .lock()
        .unwrap()
        .knotes_to_guest(events, KEVENT_QOS_SIZE);
    copy_out(k, a.x[3], events)?;
    Ok((n as u64, 0))
}

/// The guest's workqueue kqueue, created and watched on first use.
fn workq_kqueue(process: &Arc<Process>) -> Result<Arc<WorkqKqueue>, i32> {
    let mut slot = process.workq_kqueue.lock().unwrap();
    if let Some(kq) = slot.as_ref() {
        return Ok(kq.clone());
    }
    // SAFETY: kqueue() returns a new descriptor or -1.
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        return Err(libc::ENOMEM);
    }
    let kq = Arc::new(WorkqKqueue {
        // SAFETY: a fresh descriptor this process owns.
        fd: unsafe { OwnedFd::from_raw_fd(fd) },
        state: Mutex::default(),
    });
    // Before anyone can ask the watcher to stop.
    add_stop(fd)?;
    *slot = Some(kq.clone());
    let (process, watched) = (process.clone(), kq.clone());
    std::thread::Builder::new()
        .name("guest workqueue kqueue watcher".into())
        .spawn(move || watch(process, watched))
        .map_err(|_| libc::EAGAIN)?;
    Ok(kq)
}

/// Collect events as they fire and wake a thread for each bucket that has some.
fn watch(process: Arc<Process>, kq: Arc<WorkqKqueue>) {
    let mut events = vec![0u8; WQ_KEVENT_LIST_LEN * KEVENT_QOS_SIZE];
    loop {
        let n = match host_kevent(kq.fd.as_raw_fd(), &[], &mut events, 0) {
            Ok(n) => n,
            Err(libc::EINTR) => continue,
            Err(e) => {
                eprintln!("rosemary-hv: workqueue kqueue failed: errno {e}");
                std::process::exit(134);
            }
        };
        let events = &events[..n * KEVENT_QOS_SIZE];
        if events.chunks(KEVENT_QOS_SIZE).any(is_stop) {
            return;
        }
        for bucket in kq.queue(events) {
            crate::workq::request_kevent_thread(&process, bucket);
        }
    }
}

const EVFILT_USER: i16 = -10;
const NOTE_TRIGGER: u32 = 0x0100_0000;
/// The knote that stops a watcher thread: user-specific data no knote
/// the guest registers through this kernel has.
const STOP_IDENT: u64 = 0;
const STOP_UDATA: u64 = u64::MAX;

fn stop_change(flags: u16, fflags: u32) -> [u8; KEVENT_QOS_SIZE] {
    let mut c = [0u8; KEVENT_QOS_SIZE];
    put(&mut c, KEV_IDENT, &STOP_IDENT.to_le_bytes());
    put(&mut c, KEV_FILTER, &EVFILT_USER.to_le_bytes());
    put(
        &mut c,
        KEV_FLAGS,
        &(flags | EV_UDATA_SPECIFIC).to_le_bytes(),
    );
    put(&mut c, KEV_UDATA, &STOP_UDATA.to_le_bytes());
    put(&mut c, KEV_FFLAGS, &fflags.to_le_bytes());
    c
}

/// Register the knote [`trigger_stop`] fires on host kqueue `kq`.
pub(crate) fn add_stop(kq: i32) -> Result<(), i32> {
    host_kevent(kq, &stop_change(EV_ADD | EV_CLEAR, 0), &mut [], 0).map(drop)
}

/// End the watcher of host kqueue `kq`, which lets go of its process.
pub(crate) fn trigger_stop(kq: i32) {
    let _ = host_kevent(kq, &stop_change(0, NOTE_TRIGGER), &mut [], 0);
}

fn is_stop(e: &[u8]) -> bool {
    u16_at(e, KEV_FILTER) as i16 == EVFILT_USER
        && u64_at(e, KEV_IDENT) == STOP_IDENT
        && u64_at(e, KEV_UDATA) == STOP_UDATA
}

/// Stop the workqueue kqueue's watcher, so it lets go of the process.
pub fn stop_watcher(process: &Process) {
    if let Some(kq) = process.workq_kqueue.lock().unwrap().take() {
        trigger_stop(kq.fd.as_raw_fd());
    }
}

/// Where a servicing thread's events and received messages go.
pub struct Delivery {
    pub kevent_list: u64,
    pub count: usize,
    /// Bottom of the data buffer plus the bytes still free: the thread's stack top.
    pub data_top: u64,
}

/// Hand up to [`WQ_KEVENT_LIST_LEN`] of `bucket`'s events to the calling
/// thread at `kevent_list`, receiving messages into the data buffer below
/// it. With no events left the bucket is released and `None` returned.
pub fn deliver(k: &mut Kernel, bucket: usize, kevent_list: u64) -> Option<Delivery> {
    let kq = workq_kqueue(&k.process).ok()?;
    let (mut events, knotes): (Vec<Event>, Vec<Option<Knote>>) = {
        let mut state = kq.state.lock().unwrap();
        let b = &mut state.buckets[bucket];
        if b.events.is_empty() {
            b.servicing = false;
            return None;
        }
        let take = b.events.len().min(WQ_KEVENT_LIST_LEN);
        b.events.drain(..take).unzip()
    };
    let data_buf = kevent_list - WQ_KEVENT_DATA_SIZE;
    let mut available = WQ_KEVENT_DATA_SIZE;
    for (e, knote) in events.iter_mut().zip(&knotes) {
        let Some(knote) = knote else { continue };
        put(e, KEV_QOS, &knote.qos.to_le_bytes());
        if let Some(options) = knote.receive {
            available = receive(k, e, options, data_buf, available);
        }
    }
    let mut list: Vec<u8> = events.concat();
    k.process
        .fds
        .lock()
        .unwrap()
        .knotes_to_guest(&mut list, KEVENT_QOS_SIZE);
    if copy_out(k, kevent_list, &list).is_err() {
        eprintln!("[hv] could not deliver workqueue events");
    }
    Some(Delivery {
        kevent_list,
        count: events.len(),
        data_top: data_buf + available,
    })
}

/// Receive the message an `EVFILT_MACHPORT` event announces into the top of
/// the free part of the data buffer, and fill the event as libdispatch reads
/// it: `ext[0]` buffer, `ext[1]` size, `fflags` the `mach_msg_return_t`,
/// `data` the port. Returns the bytes still free.
pub(crate) fn receive(
    k: &mut Kernel,
    e: &mut Event,
    options: u32,
    data_buf: u64,
    available: u64,
) -> u64 {
    let port = u64_at(e, KEV_IDENT);
    // (data, options, bits|send_size, ports, voucher|id, descs|rcv_name, rcv_size, timeout)
    let x = [
        data_buf,
        u64::from(options) | MACH_RCV_TIMEOUT,
        0,
        0,
        0,
        port << 32,
        available,
        0,
    ];
    let kr = crate::mach_msg::trap(k, &x) as u32;
    let header = copy_in(k, data_buf, 8).unwrap_or_else(|_| vec![0; 8]);
    let msgh_size = u64::from(u32_at(&header, 4));
    let (mut buffer, mut size) = (0, 0);
    let mut left = available;
    if kr == 0 {
        let trailer = copy_in(k, data_buf + msgh_size + TRAILER_SIZE_FIELD, 4)
            .map_or(0, |t| u64::from(u32_at(&t, 0)));
        size = msgh_size + trailer;
        let at = (data_buf + available - size) & !(MESSAGE_ALIGN - 1);
        if at != data_buf {
            let bytes = copy_in(k, data_buf, size as usize).unwrap_or_default();
            let _ = copy_out(k, at, &bytes);
        }
        buffer = at;
        left = at - data_buf;
    } else if kr == MACH_RCV_TOO_LARGE && u64::from(options) & MACH_RCV_LARGE != 0 {
        // Still queued; libdispatch receives it itself into a bigger buffer.
        size = msgh_size;
    }
    put(e, KEV_FFLAGS, &kr.to_le_bytes());
    put(e, KEV_DATA, &port.to_le_bytes());
    put(e, KEV_EXT, &buffer.to_le_bytes());
    put(e, KEV_EXT + 8, &size.to_le_bytes());
    // FIXME (ACCURACY): ext[2]'s high half should carry the message's
    // priority; it reports none, so no QoS override is applied.
    put(e, KEV_EXT + 16, &0u64.to_le_bytes());
    put(e, KEV_EXT + 24, &0u64.to_le_bytes());
    left
}

/// Unbind `bucket` from a thread that stopped servicing it, rewaking if
/// events are still queued.
pub fn release_bucket(process: &Arc<Process>, bucket: usize) {
    let Ok(kq) = workq_kqueue(process) else {
        return;
    };
    let rewake = {
        let mut state = kq.state.lock().unwrap();
        let b = &mut state.buckets[bucket];
        b.servicing = !b.events.is_empty();
        b.servicing
    };
    if rewake {
        crate::workq::request_kevent_thread(process, bucket);
    }
}

/// Apply the changes a servicing thread returns with `WQOPS_THREAD_KEVENT_RETURN`.
pub fn apply_workq_changes(k: &mut Kernel, changelist: u64, count: usize) -> Result<(), i32> {
    if count == 0 {
        return Ok(());
    }
    if count > MAX_EVENTS {
        return Err(libc::EINVAL);
    }
    let changes = copy_in(k, changelist, count * KEVENT_QOS_SIZE)?;
    check_changes(&changes, true)?;
    // Errors come back as events, which a parking thread has nowhere to put.
    let mut errors = vec![0u8; count * KEVENT_QOS_SIZE];
    workq_kqueue(&k.process)?
        .register(
            &changes,
            &mut errors,
            KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS,
        )
        .map(|_| ())
}
