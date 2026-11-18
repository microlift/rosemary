use super::super::{entry, info, vm};
use super::*;

const READ: i32 = 1;
const WRITE: i32 = 2;
const NAMED_CREATE: i32 = 0x20000;
const ANYWHERE: i32 = 1;

fn entry(size: u64, protection: i32, parent: Name, offset: u64) -> Name {
    let mut size = size;
    let mut name = 0;
    let flags = if parent == 0 { NAMED_CREATE } else { 0 };
    unsafe {
        assert_eq!(
            entry::mach_make_memory_entry_64(
                space::TASK_SELF,
                &mut size,
                offset,
                protection | flags,
                &mut name,
                parent
            ),
            0
        )
    };
    name
}

fn map(name: Name, size: u64, protection: i32) -> Result<u64, i32> {
    let mut address = 0;
    let status = unsafe {
        vm::mach_vm_map(
            space::TASK_SELF,
            &mut address,
            size,
            0,
            ANYWHERE,
            name,
            0,
            0,
            protection,
            protection,
            0,
        )
    };
    if status == 0 {
        Ok(address)
    } else {
        Err(status)
    }
}

fn port() -> Name {
    let mut name = 0;
    unsafe {
        assert_eq!(
            space::mach_port_allocate(space::TASK_SELF, space::RIGHT_RECEIVE, &mut name),
            0
        )
    };
    assert_eq!(
        space::mach_port_insert_right(space::TASK_SELF, name, name, MAKE_SEND),
        0
    );
    name
}

fn message(port: Name, rights: &[(Name, u8)]) -> Vec<u8> {
    let size = HEADER + BODY + rights.len() * DESCRIPTOR;
    let mut bytes = vec![0; size];
    bytes[0..4].copy_from_slice(&(BITS_COMPLEX | COPY_SEND).to_le_bytes());
    bytes[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    bytes[8..12].copy_from_slice(&port.to_le_bytes());
    bytes[HEADER..HEADER + 4].copy_from_slice(&(rights.len() as u32).to_le_bytes());
    for (i, (name, disposition)) in rights.iter().enumerate() {
        let at = HEADER + BODY + i * DESCRIPTOR;
        bytes[at..at + 4].copy_from_slice(&name.to_le_bytes());
        bytes[at + DESCRIPTOR_DISPOSITION_AT] = *disposition;
    }
    bytes
}

fn receive(port: Name) -> Vec<u8> {
    let mut bytes = vec![0; 512];
    unsafe {
        assert_eq!(
            mach_msg(
                bytes.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                bytes.len() as u32,
                port,
                1000,
                0
            ),
            0
        )
    };
    bytes
}

fn refs(name: Name) -> u32 {
    space::with_right(name, |right| match right {
        space::Right::Memory { refs, .. } => *refs,
        _ => 0,
    })
    .unwrap_or(0)
}

#[test]
fn copied_memory_rights_coalesce_but_distinct_entries_remain_distinct() {
    let page = info::page_size();
    let parent = entry(page * 3, READ | WRITE, 0, 0);
    let a = entry(page, READ, parent, page);
    let b = entry(page, READ, parent, page);
    let port = port();
    let mut bytes = message(
        port,
        &[
            (a, COPY_SEND as u8),
            (a, COPY_SEND as u8),
            (b, COPY_SEND as u8),
        ],
    );
    unsafe {
        assert_eq!(
            mach_msg(
                bytes.as_mut_ptr().cast(),
                SEND_MSG,
                bytes.len() as u32,
                0,
                0,
                0,
                0
            ),
            0
        )
    };
    let mut got = receive(port);
    assert_eq!([word(&got, 28), word(&got, 40), word(&got, 52)], [a, a, b]);
    assert_ne!(a, b);
    assert_eq!((refs(a), refs(b)), (3, 2));
    assert!(map(a, page, WRITE).is_err());
    unsafe { mach_msg_destroy(got.as_mut_ptr().cast()) };
    assert_eq!((refs(a), refs(b)), (1, 1));
    for name in [a, b, parent] {
        assert_eq!(space::mach_port_deallocate(space::TASK_SELF, name), 0);
    }
    assert_eq!(space::mach_port_destroy(space::TASK_SELF, port), 0);
}

#[test]
fn moved_memory_keeps_backing_and_offset_after_sender_deallocates_and_unmaps() {
    let page = info::page_size();
    let parent = entry(page * 3, READ | WRITE, 0, 0);
    let mapping = map(parent, page * 3, READ | WRITE).unwrap();
    unsafe { ((mapping + page) as *mut u32).write(0x1234abcd) };
    let window = entry(page, READ, parent, page);
    let port = port();
    let mut bytes = message(port, &[(window, MOVE_SEND as u8)]);
    unsafe {
        assert_eq!(
            mach_msg(
                bytes.as_mut_ptr().cast(),
                SEND_MSG,
                bytes.len() as u32,
                0,
                0,
                0,
                0
            ),
            0
        )
    };
    assert_eq!(refs(window), 0);
    assert_eq!(space::mach_port_deallocate(space::TASK_SELF, parent), 0);
    assert_eq!(
        unsafe { vm::vm_deallocate(space::TASK_SELF, mapping, page * 3) },
        0
    );
    let got = receive(port);
    let adopted = word(&got, 28);
    let mapping = map(adopted, page, READ).unwrap();
    assert_eq!(unsafe { (mapping as *const u32).read() }, 0x1234abcd);
    assert_eq!(space::mach_port_deallocate(space::TASK_SELF, adopted), 0);
    assert_eq!(unsafe { (mapping as *const u32).read() }, 0x1234abcd);
    assert_eq!(
        unsafe { vm::vm_deallocate(space::TASK_SELF, mapping, page) },
        0
    );
    assert_eq!(space::mach_port_destroy(space::TASK_SELF, port), 0);
}

#[test]
fn a_failed_send_keeps_moved_memory_rights_and_original_reference_counts() {
    let name = entry(info::page_size(), READ | WRITE, 0, 0);
    let port = port();
    let mut bytes = message(
        port,
        &[(name, MOVE_SEND as u8), (0xdeadbeef, COPY_SEND as u8)],
    );
    assert_eq!(
        unsafe {
            mach_msg(
                bytes.as_mut_ptr().cast(),
                SEND_MSG,
                bytes.len() as u32,
                0,
                0,
                0,
                0,
            )
        },
        MACH_SEND_INVALID_RIGHT
    );
    assert_eq!(refs(name), 1);
    let mapping = map(name, info::page_size(), READ | WRITE).unwrap();
    assert_eq!(
        unsafe { vm::vm_deallocate(space::TASK_SELF, mapping, info::page_size()) },
        0
    );
    assert_eq!(space::mach_port_deallocate(space::TASK_SELF, name), 0);
    assert_eq!(space::mach_port_destroy(space::TASK_SELF, port), 0);
}

#[test]
fn invalid_memory_metadata_rolls_back_prior_copyout_without_writing_names() {
    let page = info::page_size();
    let name = entry(page * 2, READ | WRITE, 0, 0);
    let memory = entry::lookup(name).unwrap();
    let port = port();
    let valid = Reference {
        kind: refkind::MEMORY,
        disposition: MOVE_SEND as u8,
        fd_index: 0,
        address: memory.identity,
        size: memory.size,
        protection: memory.protection,
        ..Reference::NONE
    };
    let second = Reference {
        fd_index: 1,
        ..valid
    };
    for invalid in [
        Reference {
            fd_index: -1,
            ..second
        },
        Reference {
            offset: page * 2,
            ..second
        },
        Reference {
            memory_flags: 2,
            ..second
        },
        Reference {
            size: page,
            ..second
        },
    ] {
        let packet = encode(
            BITS_COMPLEX | COPY_SEND,
            1,
            &Reference::NONE,
            &[valid, invalid],
            &[],
            &[],
        );
        wire::send(
            space::address_of(port).unwrap(),
            &packet,
            &[memory.object.fd(), memory.object.fd()],
        )
        .unwrap();
        let mut output = [0xa5u8; 256];
        let status = unsafe {
            mach_msg(
                output.as_mut_ptr().cast(),
                RCV_MSG | RCV_TIMEOUT,
                0,
                output.len() as u32,
                port,
                1000,
                0,
            )
        };
        assert_eq!(status, MACH_RCV_BODY_ERROR);
        assert!(output.iter().all(|byte| *byte == 0xa5));
        // The adopted memory identity joins this name and increments its references.
        assert_eq!(refs(name), 1);
    }
    assert_eq!(space::mach_port_deallocate(space::TASK_SELF, name), 0);
    assert_eq!(space::mach_port_destroy(space::TASK_SELF, port), 0);
}

#[test]
fn moved_iosurface_right_keeps_and_transfers_its_shared_backing() {
    use std::os::fd::{AsRawFd, FromRawFd};

    let backing = starnix::memory::object(4096).unwrap();
    let marker = 0x1357_9bdf_u32;
    assert_eq!(
        unsafe { libc::pwrite(backing.as_raw_fd(), (&raw const marker).cast(), 4, 128) },
        4
    );
    let copied = unsafe { libc::fcntl(backing.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    assert!(copied >= 0);
    let identity = super::super::iosurface::fresh_identity();
    let name = super::super::iosurface::insert(
        identity,
        unsafe { std::os::fd::OwnedFd::from_raw_fd(copied) },
        4096,
    )
    .unwrap();
    let destination = port();
    let mut bytes = message(destination, &[(name, MOVE_SEND as u8)]);
    assert_eq!(
        unsafe {
            mach_msg(
                bytes.as_mut_ptr().cast(),
                SEND_MSG,
                bytes.len() as u32,
                0,
                0,
                0,
                0,
            )
        },
        0
    );
    assert!(super::super::iosurface::lookup(name).is_none());

    let got = receive(destination);
    let adopted = word(&got, 28);
    let (got_identity, fd, size) = super::super::iosurface::open(adopted).unwrap();
    assert_eq!((got_identity, size), (identity, 4096));
    let mut got_marker = 0u32;
    assert_eq!(
        unsafe { libc::pread(fd.as_raw_fd(), (&raw mut got_marker).cast(), 4, 128) },
        4
    );
    assert_eq!(got_marker, marker);
    assert_eq!(space::mach_port_deallocate(space::TASK_SELF, adopted), 0);
    assert_eq!(space::mach_port_destroy(space::TASK_SELF, destination), 0);
}
