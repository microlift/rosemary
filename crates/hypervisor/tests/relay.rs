//! Messages sent by a real stub, with no VM and no guest.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::path::Path;

use hypervisor::relay::{Message, Outcome, Relay, restore_sender};
use hypervisor::stub::Stub;

const MACH_PORT_RIGHT_RECEIVE: u32 = 1;
const MACH_MSG_TYPE_COPY_SEND: u32 = 19;
const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
const MACH_VOUCHER_ATTR_KEY_ALL: u32 = !0;
const MACH_VOUCHER_ATTR_COPY: u32 = 1;
const MACH_MSG_TYPE_MAKE_SEND_ONCE: u32 = 21;
const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const MACH_MSG_PORT_DESCRIPTOR: u32 = 0;
const MACH_MSG_OOL_DESCRIPTOR: u32 = 1;
const MACH_SEND_MSG: u64 = 1;
const MACH_SEND_NOTIFY: u64 = 0x80;
const MACH_SEND_INVALID_DEST: u32 = 0x1000_0003;
const MACH_SEND_TIMED_OUT: u32 = 0x1000_0004;
/// The default limit of a port's queue.
const MACH_PORT_QLIMIT_DEFAULT: usize = 5;
const MACH_SEND_TIMEOUT: u64 = 0x10;
const MACH64_SEND_MQ_CALL: u64 = 1 << 34;
const MACH_RCV_MSG: u32 = 2;
const MACH_RCV_TIMEOUT: u32 = 0x100;
/// `MACH_RCV_TRAILER_ELEMENTS(MACH_RCV_TRAILER_AUDIT)`.
const RCV_AUDIT_TRAILER: u32 = 3 << 24;
/// The pid in a trailer: after its type, size, sequence number and security token,
/// the sixth word of the audit token.
const TRAILER_PID: usize = 20 + 5 * 4;

unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_port_allocate(task: u32, right: u32, name: *mut u32) -> i32;
    fn mach_port_construct(task: u32, options: *mut u8, context: u64, name: *mut u32) -> i32;
    fn mach_port_request_notification(
        task: u32,
        name: u32,
        id: i32,
        sync: u32,
        notify: u32,
        disposition: u32,
        previous: *mut u32,
    ) -> i32;
    fn mach_port_mod_refs(task: u32, name: u32, right: u32, delta: i32) -> i32;
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
    fn mach_port_insert_right(task: u32, name: u32, port: u32, disposition: u32) -> i32;
    fn mach_reply_port() -> u32;
    fn thread_get_special_reply_port() -> u32;
    fn mach_host_self() -> u32;
    fn host_create_mach_voucher(host: u32, recipes: *const u8, size: u32, voucher: *mut u32)
    -> i32;
    fn mach_msg2_trap(
        data: *mut u8,
        options: u64,
        bits_and_send_size: u64,
        remote_and_local: u64,
        voucher_and_id: u64,
        descriptors_and_receive: u64,
        rcv_size_and_priority: u64,
        timeout: u64,
    ) -> u64;
    fn mach_msg(
        msg: *mut u8,
        option: u32,
        send_size: u32,
        rcv_size: u32,
        rcv_name: u32,
        timeout: u32,
        notify: u32,
    ) -> u32;
}

fn stub() -> (Stub, Relay) {
    Stub::spawn_from(Path::new(env!("CARGO_BIN_EXE_rosemary-hv")), "(test)").expect("a stub")
}

fn port() -> u32 {
    let mut name = 0;
    // SAFETY: a valid out-pointer.
    assert_eq!(0, unsafe {
        mach_port_allocate(mach_task_self_, MACH_PORT_RIGHT_RECEIVE, &mut name)
    });
    name
}

/// A voucher that says nothing, as the kernel makes of an empty recipe.
fn voucher() -> u32 {
    let mut name = 0;
    // SAFETY: an importance recipe without content, and a valid out-pointer.
    let kr = unsafe {
        let recipe = words(&[MACH_VOUCHER_ATTR_KEY_ALL, MACH_VOUCHER_ATTR_COPY, 0, 0]);
        host_create_mach_voucher(
            mach_host_self(),
            recipe.as_ptr(),
            recipe.len() as u32,
            &mut name,
        )
    };
    assert_eq!(kr, 0);
    assert_ne!(name, 0, "a voucher");
    name
}

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn word(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// A message to `to` with `body` after its header, and a reply port if not 0.
fn message(to: u32, reply: u32, complex: u32, body: &[u8]) -> Message {
    let reply_bits = if reply == 0 {
        0
    } else {
        MACH_MSG_TYPE_MAKE_SEND_ONCE << 8
    };
    let mut data = vec![0; 24];
    data.extend(body);
    Message {
        options: MACH_SEND_MSG | MACH_SEND_TIMEOUT | MACH64_SEND_MQ_CALL,
        bits: MACH_MSG_TYPE_MAKE_SEND | reply_bits | complex,
        id: 77,
        ports: [to, reply, 0],
        data,
        ..Default::default()
    }
}

/// What arrived at `port`, with its trailer.
fn receive(port: u32) -> Vec<u8> {
    receive_parts(port).0
}

/// What arrived at `port`, with its trailer, and its auxiliary data.
fn receive_parts(port: u32) -> (Vec<u8>, Vec<u8>) {
    const MACH64_MSG_VECTOR: u64 = 1 << 32;
    let (mut b, mut aux) = (vec![0u8; 4096], vec![0u8; 128]);
    let mut vectors = [
        (b.as_mut_ptr(), 0u64, [0, b.len() as u32]),
        (aux.as_mut_ptr(), 0u64, [0, aux.len() as u32]),
    ];
    let options = u64::from(MACH_RCV_MSG | MACH_RCV_TIMEOUT | RCV_AUDIT_TRAILER);
    // SAFETY: the vectors are `mach_msg_vector_t`s for the buffers.
    let kr = unsafe {
        mach_msg2_trap(
            vectors.as_mut_ptr().cast(),
            options | MACH64_MSG_VECTOR,
            0,
            0,
            0,
            u64::from(port) << 32,
            vectors.len() as u64,
            5000,
        )
    };
    assert_eq!(kr, 0, "{kr:#x}");
    (b, aux)
}

/// What a guest with `stub` receives at `port`.
fn guest_receives(port: u32, stub: &Stub) -> Vec<u8> {
    let (mut msg, aux) = receive_parts(port);
    restore_sender(&mut msg, &aux, &stub.audit_token());
    msg
}

#[test]
fn a_relayed_message_is_the_stubs_and_arrives_whole() {
    let (stub, relay) = stub();
    let (to, carried) = (port(), port());
    // SAFETY: the calling thread's own port, of the kind XPC waits at.
    let reply = unsafe { thread_get_special_reply_port() };
    let memory = b"out of line".to_vec();
    let address = memory.as_ptr() as u64;
    let body = words(&[
        2,
        carried,
        0,
        MACH_MSG_TYPE_MAKE_SEND << 16 | MACH_MSG_PORT_DESCRIPTOR << 24,
        address as u32,
        (address >> 32) as u32,
        MACH_MSG_OOL_DESCRIPTOR << 24,
        memory.len() as u32,
        0x1234_5678,
    ]);
    let mut sent = message(to, reply, MACH_MSGH_BITS_COMPLEX, &body);
    sent.ports[2] = voucher();
    sent.bits |= MACH_MSG_TYPE_COPY_SEND << 16;
    assert!(matches!(relay.deliver(&sent, || false), Outcome::Sent));

    let got = receive(to);
    let size = word(&got, 4) as usize;
    assert_eq!(size, sent.data.len());
    assert_eq!(word(&got, 20), 77);
    assert_ne!(word(&got, 28), carried, "the stub's port stands in for it");
    assert_eq!(word(&got, size - 4), 0x1234_5678);
    let at = u64::from(word(&got, 40)) | u64::from(word(&got, 44)) << 32;
    // SAFETY: the kernel mapped the region for this message.
    let mapped = unsafe { core::slice::from_raw_parts(at as *const u8, memory.len()) };
    assert_eq!(mapped, memory);
    assert_eq!(word(&got, size + TRAILER_PID), stub.pid() as u32);

    answer(&got, 78);
    let (passed_on, aux) = receive_parts(reply);
    assert_eq!(word(&passed_on, 20), 78);
    assert_eq!(word(&passed_on, 4), 24);
    let mut got = passed_on.clone();
    assert!(restore_sender(&mut got, &aux, &stub.audit_token()));
    assert_eq!(word(&got, 24 + TRAILER_PID), std::process::id());

    // Anyone but the stub is who the kernel says.
    let mut forged = passed_on.clone();
    restore_sender(&mut forged, &aux, &[0; 8]);
    assert_eq!(forged, passed_on);
    stub.finish(0);
}

/// Answer the message in `got` with `id` and nothing else.
fn answer(got: &[u8], id: u32) {
    let mut answer = words(&[word(got, 0) & 0x1f, 24, word(got, 8), 0, 0, id]);
    // SAFETY: a header alone.
    assert_eq!(0, unsafe {
        mach_msg(answer.as_mut_ptr(), MACH_SEND_MSG as u32, 24, 0, 0, 0, 0)
    });
}

/// A port made with the `mach_port_options_t` flags `flags`.
fn port_with(flags: u32) -> u32 {
    const MPO_ANONYMOUS_SERVICE: u32 = !0 - 1;
    let mut options = words(&[flags, 0, MPO_ANONYMOUS_SERVICE, 0, 0, 0]);
    let mut name = 0;
    // SAFETY: the options are as long as their type, and a valid out-pointer.
    let kr = unsafe { mach_port_construct(mach_task_self_, options.as_mut_ptr(), 0, &mut name) };
    assert_eq!(kr, 0, "{kr:#x}");
    name
}

/// The kind of port services wait for replies at.
fn strict_reply_port() -> u32 {
    const MPO_REPLY_PORT: u32 = 0x1000;
    port_with(MPO_REPLY_PORT)
}

/// Send the header `bits`, `to`, `reply`, `id` from this task, as a service would.
fn send(bits: u32, to: u32, reply: u32, id: u32) -> u32 {
    let mut header = words(&[bits, 24, to, reply, 0, id]);
    // SAFETY: a header alone.
    unsafe {
        mach_msg(
            header.as_mut_ptr(),
            (MACH_SEND_MSG | MACH_SEND_TIMEOUT) as u32,
            24,
            0,
            0,
            1000,
            0,
        )
    }
}

/// Give a service the right to send to `guest`, and return what it got.
fn give_service(relay: &Relay, guest: u32) -> u32 {
    let service = port();
    let body = words(&[1, guest, 0, MACH_MSG_TYPE_MAKE_SEND << 16]);
    let m = message(service, 0, MACH_MSGH_BITS_COMPLEX, &body);
    assert!(matches!(relay.deliver(&m, || false), Outcome::Sent));
    word(&receive(service), 28)
}

#[test]
fn a_service_asks_and_the_stub_answers() {
    const MACH_MSG_TYPE_MOVE_SEND_ONCE: u32 = 18;
    const MPO_ENFORCE_REPLY_PORT_SEMANTICS: u32 = 0x2000;
    let (stub, relay) = stub();
    // It insists on a real reply port, as some of XPC's do.
    let guest = port_with(MPO_ENFORCE_REPLY_PORT_SEMANTICS);
    let given = give_service(&relay, guest);
    assert_ne!(given, guest);
    // SAFETY: the calling thread's own port, and a new one.
    let (special, plain) = unsafe { (thread_get_special_reply_port(), mach_reply_port()) };
    for service in [strict_reply_port(), plain, special] {
        let bits = MACH_MSG_TYPE_COPY_SEND | MACH_MSG_TYPE_MAKE_SEND_ONCE << 8;
        assert_eq!(0, send(bits, given, service, 80));
        let asked = guest_receives(guest, &stub);
        assert_eq!(word(&asked, 20), 80);
        assert_eq!(word(&asked, 24 + TRAILER_PID), std::process::id());

        let mut m = message(word(&asked, 8), 0, 0, &[]);
        m.bits = MACH_MSG_TYPE_MOVE_SEND_ONCE;
        let outcome = relay.deliver(&m, || false);
        assert!(matches!(outcome, Outcome::Sent), "{outcome:x?}");
        let answered = receive(service);
        assert_eq!(word(&answered, 20), 77);
        assert_eq!(word(&answered, 24 + TRAILER_PID), stub.pid() as u32);
    }
    stub.finish(0);
}

#[test]
fn a_guest_port_has_one_stand_in() {
    let (stub, relay) = stub();
    let guest = port();
    assert_eq!(give_service(&relay, guest), give_service(&relay, guest));
    assert_ne!(give_service(&relay, guest), give_service(&relay, port()));
    stub.finish(0);
}

#[test]
fn messages_wait_in_order_for_a_guest_with_a_full_queue() {
    let (stub, relay) = stub();
    let (guest, other) = (port(), port());
    let (given, given_other) = (give_service(&relay, guest), give_service(&relay, other));
    let ids = 100..100 + 3 * MACH_PORT_QLIMIT_DEFAULT as u32;
    std::thread::scope(|s| {
        s.spawn(|| {
            for id in ids.clone() {
                assert_eq!(0, send(MACH_MSG_TYPE_COPY_SEND, given, 0, id));
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(0, send(MACH_MSG_TYPE_COPY_SEND, given_other, 0, 99));
        for (port, id) in [(other, 99)]
            .into_iter()
            .chain(ids.clone().map(|id| (guest, id)))
        {
            let got = guest_receives(port, &stub);
            assert_eq!(word(&got, 20), id);
        }
    });
    stub.finish(0);
}

#[test]
fn a_port_dies_for_the_service_with_the_guests() {
    let (stub, relay) = stub();
    let guest = port();
    let given = give_service(&relay, guest);
    // SAFETY: the port just made.
    unsafe { mach_port_mod_refs(mach_task_self_, guest, MACH_PORT_RIGHT_RECEIVE, -1) };
    let gone = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        send(MACH_MSG_TYPE_COPY_SEND, given, 0, 1) == MACH_SEND_INVALID_DEST
    });
    assert!(gone);
    stub.finish(0);
}

/// A port the kernel lets move once, with a send right.
fn connection_port() -> u32 {
    const MPO_CONNECTION_PORT: u32 = 0x800;
    const MPO_INSERT_SEND_RIGHT: u32 = 0x10;
    port_with(MPO_CONNECTION_PORT | MPO_INSERT_SEND_RIGHT)
}

#[test]
fn a_connection_to_the_guest_works_both_ways() {
    const MACH_MSG_TYPE_MOVE_RECEIVE: u32 = 16;
    let (stub, relay) = stub();
    let guest = port();
    let given = give_service(&relay, guest);
    let (to_guest, to_client) = (connection_port(), connection_port());
    let bits = MACH_MSG_TYPE_COPY_SEND | MACH_MSGH_BITS_COMPLEX;
    let mut m = words(&[bits, 52, given, 0, 0, 81, 2]);
    for (port, disposition) in [
        (to_guest, MACH_MSG_TYPE_MOVE_RECEIVE),
        (to_client, MACH_MSG_TYPE_MAKE_SEND),
    ] {
        m.extend(words(&[port, 0, disposition << 16]));
    }
    // SAFETY: a header, a count and two descriptors.
    assert_eq!(0, unsafe {
        mach_msg(m.as_mut_ptr(), MACH_SEND_MSG as u32, 52, 0, 0, 0, 0)
    });
    let got = guest_receives(guest, &stub);
    let (guest_end, client_end) = (word(&got, 28), word(&got, 40));

    assert_eq!(0, send(MACH_MSG_TYPE_COPY_SEND, to_guest, 0, 82));
    assert_eq!(word(&guest_receives(guest_end, &stub), 20), 82);
    let mut m = message(client_end, 0, 0, &[]);
    m.bits = MACH_MSG_TYPE_COPY_SEND;
    assert!(matches!(relay.deliver(&m, || false), Outcome::Sent));
    let got = receive(to_client);
    assert_eq!(word(&got, 20), 77);
    assert_eq!(word(&got, 24 + TRAILER_PID), stub.pid() as u32);
    stub.finish(0);
}

#[test]
fn the_guest_hears_when_the_service_is_gone() {
    const MACH_NOTIFY_NO_SENDERS: i32 = 0o106;
    let (stub, relay) = stub();
    let (guest, told) = (port(), port());
    let given = give_service(&relay, guest);
    let mut previous = 0;
    // SAFETY: ports of this task, and a valid out-pointer.
    let kr = unsafe {
        mach_port_request_notification(
            mach_task_self_,
            guest,
            MACH_NOTIFY_NO_SENDERS,
            0,
            told,
            MACH_MSG_TYPE_MAKE_SEND_ONCE,
            &mut previous,
        ) | mach_port_deallocate(mach_task_self_, given)
    };
    assert_eq!(kr, 0);
    assert_eq!(word(&receive(told), 20), MACH_NOTIFY_NO_SENDERS as u32);

    // It can be given again.
    let given = give_service(&relay, guest);
    assert_eq!(0, send(MACH_MSG_TYPE_COPY_SEND, given, 0, 5));
    let got = guest_receives(guest, &stub);
    assert_eq!(word(&got, 20), 5);
    stub.finish(0);
}

#[test]
fn a_message_the_queue_has_no_room_for_comes_back() {
    let (stub, relay) = stub();
    let (to, carried) = (port(), port());
    // SAFETY: makes a port.
    let reply = unsafe { mach_reply_port() };
    for _ in 0..MACH_PORT_QLIMIT_DEFAULT {
        let m = message(to, 0, 0, &[]);
        assert!(matches!(relay.deliver(&m, || false), Outcome::Sent));
    }
    let body = words(&[1, carried, 0, MACH_MSG_TYPE_MAKE_SEND << 16, 9]);
    let full = message(to, reply, MACH_MSGH_BITS_COMPLEX, &body);
    let Outcome::Refused(kr, back) = relay.deliver(&full, || false) else {
        panic!("not refused");
    };
    assert_eq!(kr, MACH_SEND_TIMED_OUT);
    assert_eq!([back.ports[0], back.ports[2]], [to, 0]);
    assert_eq!(back.id, 77);
    assert_eq!(word(&back.data, 28), carried);
    assert_eq!(back.data.len(), full.data.len());

    // Its rights are good for another try.
    receive(to);
    assert!(matches!(relay.deliver(&back, || false), Outcome::Sent));
    for _ in 1..MACH_PORT_QLIMIT_DEFAULT {
        receive(to);
    }
    answer(&receive(to), 79);
    let got = guest_receives(reply, &stub);
    assert_eq!(word(&got, 20), 79);
    stub.finish(0);
}

#[test]
fn the_sender_hears_when_a_full_queue_has_room() {
    const MACH_NOTIFY_SEND_POSSIBLE: i32 = 0o102;
    let (stub, relay) = stub();
    let (to, told) = (port(), port());
    let mut previous = 0;
    // SAFETY: rights to ports of this task, and a valid out-pointer.
    let kr = unsafe {
        mach_port_insert_right(mach_task_self_, to, to, MACH_MSG_TYPE_MAKE_SEND)
            | mach_port_request_notification(
                mach_task_self_,
                to,
                MACH_NOTIFY_SEND_POSSIBLE,
                0,
                told,
                MACH_MSG_TYPE_MAKE_SEND_ONCE,
                &mut previous,
            )
    };
    assert_eq!(kr, 0, "{kr:#x}");
    let mut m = message(to, 0, 0, &[]);
    m.options |= MACH_SEND_NOTIFY;
    for _ in 0..MACH_PORT_QLIMIT_DEFAULT {
        assert!(matches!(relay.deliver(&m, || false), Outcome::Sent));
    }
    assert!(matches!(
        relay.deliver(&m, || false),
        Outcome::Refused(MACH_SEND_TIMED_OUT, _)
    ));
    // All that arrived is what was sent.
    for _ in 0..MACH_PORT_QLIMIT_DEFAULT {
        assert_eq!(word(&receive(to), 20), 77);
    }
    assert_eq!(word(&receive(told), 20), MACH_NOTIFY_SEND_POSSIBLE as u32);
    stub.finish(0);
}

#[test]
fn a_dead_stubs_messages_fail() {
    let (stub, relay) = stub();
    let to = port();
    let m = message(to, 0, 0, &[]);
    assert!(matches!(relay.deliver(&m, || false), Outcome::Sent));
    // SAFETY: kills and reaps the child just started.
    unsafe {
        libc::kill(stub.pid(), libc::SIGKILL);
        libc::waitpid(stub.pid(), &mut 0, 0);
    }
    assert!(matches!(
        relay.deliver(&m, || false),
        Outcome::Failed(MACH_SEND_INVALID_DEST)
    ));
}
