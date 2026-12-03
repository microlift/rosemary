use super::*;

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

fn post(port: Name, id: i32) {
    let mut header = [COPY_SEND, HEADER as u32, port, 0, 0, id as u32];
    unsafe {
        assert_eq!(
            mach_msg(
                header.as_mut_ptr().cast(),
                SEND_MSG,
                HEADER as u32,
                0,
                0,
                0,
                0
            ),
            0
        )
    };
}

fn receive(port: Name, selector: u32, buffer: &mut [u8], large: bool) -> i32 {
    unsafe {
        mach_msg(
            buffer.as_mut_ptr().cast(),
            RCV_MSG | RCV_TIMEOUT | ((selector << 24) as i32) | if large { RCV_LARGE } else { 0 },
            0,
            buffer.len() as u32,
            port,
            0,
            0,
        )
    }
}

#[test]
fn selected_trailers_have_native_packed_layout_sender_identity_sequence_and_context() {
    let port = port();
    assert_eq!(
        space::mach_port_set_context(space::TASK_SELF, port, 0x1234_5678_9abc_def0),
        0
    );
    let token = crate::audit::current_token().unwrap();
    for (sequence, (selector, length)) in [
        (0, 8),
        (1, 12),
        (2, 20),
        (3, 52),
        (4, 60),
        (7, 68),
        (15, 68),
    ]
    .into_iter()
    .enumerate()
    {
        post(port, 17);
        let mut buffer = [0xa5u8; 160];
        assert_eq!(receive(port, selector, &mut buffer, false), 0);
        assert_eq!(
            (word(&buffer, HEADER), word(&buffer, HEADER + 4)),
            (0, length)
        );
        if length >= 12 {
            assert_eq!(word(&buffer, HEADER + 8), sequence as u32);
        }
        if length >= 20 {
            assert_eq!(
                [word(&buffer, HEADER + 12), word(&buffer, HEADER + 16)],
                [token.values[1], token.values[2]]
            );
        }
        if length >= 52 {
            assert_eq!(
                std::array::from_fn::<_, 8, _>(|i| word(&buffer, HEADER + 20 + 4 * i)),
                token.values
            );
        }
        if length >= 60 {
            assert_eq!(
                u64::from_le_bytes(buffer[HEADER + 52..HEADER + 60].try_into().unwrap()),
                0x1234_5678_9abc_def0
            );
        }
        assert!(
            buffer[HEADER + length as usize..]
                .iter()
                .all(|byte| *byte == 0xa5)
        );
    }
    assert_eq!(space::mach_port_destroy(space::TASK_SELF, port), 0);
}

#[test]
fn a_large_peek_does_not_advance_sequence_and_moving_the_receiver_preserves_it() {
    let port = port();
    assert_eq!(
        space::mach_port_set_context(space::TASK_SELF, port, 0x3141_5926_5358_9793),
        0
    );
    post(port, 1);
    let mut small = [0xa5u8; 32];
    assert_eq!(receive(port, 3, &mut small, true), MACH_RCV_TOO_LARGE);
    assert_eq!(word(&small, 4), HEADER as u32);
    assert!(small[HEADER..].iter().all(|byte| *byte == 0xa5));
    let moved = space::move_receive(port).unwrap();
    let moved = space::insert_receive(moved);
    let mut output = [0u8; 128];
    assert_eq!(receive(moved, 4, &mut output, false), 0);
    assert_eq!((word(&output, 20), word(&output, HEADER + 8)), (1, 0));
    assert_eq!(
        u64::from_le_bytes(output[HEADER + 52..HEADER + 60].try_into().unwrap()),
        0x3141_5926_5358_9793
    );
    post(port, 2);
    assert_eq!(receive(moved, 3, &mut output, false), 0);
    assert_eq!((word(&output, 20), word(&output, HEADER + 8)), (2, 1));
    assert_eq!(space::mach_port_deallocate(space::TASK_SELF, port), 0);
    assert_eq!(space::mach_port_destroy(space::TASK_SELF, moved), 0);
}

#[test]
fn audit_identity_is_snapshotted_before_later_task_credential_changes() {
    struct Restore(server::credentials::Credentials);
    impl Drop for Restore {
        fn drop(&mut self) {
            crate::credentials::start(Some(self.0.clone()), server::credentials::SetId::default());
        }
    }
    let restore = Restore(crate::credentials::current());
    let port = port();
    let token = crate::audit::current_token().unwrap();
    post(port, 3);
    let mut changed = restore.0.clone();
    changed.euid = changed.euid.wrapping_add(1);
    crate::credentials::start(Some(changed), server::credentials::SetId::default());
    let mut output = [0u8; 128];
    assert_eq!(receive(port, 3, &mut output, false), 0);
    assert_eq!(
        std::array::from_fn::<_, 8, _>(|i| word(&output, HEADER + 20 + 4 * i)),
        token.values
    );
    assert_eq!(space::mach_port_destroy(space::TASK_SELF, port), 0);
    drop(restore);
}

#[test]
fn a_snapshot_cannot_claim_a_different_kernel_sender_pid() {
    let port = port();
    let address = space::address_of(port).unwrap();
    let mut packet = encode(COPY_SEND, 4, &Reference::NONE, &[], &[], &[]);
    trailer::Snapshot::sender().unwrap().append(&mut packet);
    let pid_offset = envelope::FIXED + 24 + 5 * 4;
    packet[pid_offset..pid_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    wire::send(address, &packet, &[]).unwrap();
    let mut output = [0xa5u8; 128];
    assert_eq!(receive(port, 3, &mut output, false), MACH_RCV_BODY_ERROR);
    assert!(output.iter().all(|byte| *byte == 0xa5));
    let packet = encode(COPY_SEND, 5, &Reference::NONE, &[], &[], &[]);
    wire::send(address, &packet, &[]).unwrap();
    assert_eq!(
        receive(port, 3, &mut output, false),
        MACH_RCV_INVALID_TRAILER
    );
    assert_eq!(space::mach_port_destroy(space::TASK_SELF, port), 0);
}
