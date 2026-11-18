use super::*;

fn change(queue: c_int, event: Kevent) -> c_int {
    unsafe { kevent(queue, &event, 1, std::ptr::null_mut(), 0, std::ptr::null()) }
}

fn collect(queue: c_int) -> Vec<Kevent> {
    let mut events = [Kevent::default(); 8];
    let timeout = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let count = unsafe {
        kevent(
            queue,
            std::ptr::null(),
            0,
            events.as_mut_ptr(),
            events.len() as c_int,
            &timeout,
        )
    };
    assert!(count >= 0);
    events[..count as usize].to_vec()
}

fn pipe() -> [c_int; 2] {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    fds
}

unsafe fn close(queue: c_int, fds: [c_int; 2]) {
    unsafe {
        crate::net::descriptor::close(queue);
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
}

#[test]
fn ordinary_and_udata_specific_registrations_do_not_replace_each_other() {
    let fds = pipe();
    let queue = kqueue();
    for (flags, udata) in [
        (EV_ADD | EV_DISPATCH, 10),
        (EV_ADD | EV_DISPATCH2, 20),
        (EV_ADD | EV_DISPATCH2, 30),
    ] {
        assert_eq!(
            change(
                queue,
                Kevent {
                    ident: fds[0] as usize,
                    filter: EVFILT_READ,
                    flags,
                    udata,
                    ..Kevent::default()
                }
            ),
            0
        );
    }
    unsafe { libc::write(fds[1], b"a".as_ptr().cast(), 1) };
    let mut ids: Vec<_> = collect(queue).iter().map(|e| e.udata).collect();
    ids.sort_unstable();
    assert_eq!(ids, [10, 20, 30]);
    assert!(collect(queue).is_empty());
    assert_eq!(
        change(
            queue,
            Kevent {
                ident: fds[0] as usize,
                filter: EVFILT_READ,
                flags: EV_ENABLE | EV_UDATA_SPECIFIC,
                udata: 20,
                ..Kevent::default()
            }
        ),
        0
    );
    assert_eq!(
        collect(queue).iter().map(|e| e.udata).collect::<Vec<_>>(),
        [20]
    );
    for udata in [20, 30] {
        assert_eq!(
            change(
                queue,
                Kevent {
                    ident: fds[0] as usize,
                    filter: EVFILT_READ,
                    flags: EV_DELETE | EV_ENABLE | EV_UDATA_SPECIFIC,
                    udata,
                    ..Kevent::default()
                }
            ),
            0
        );
    }
    assert_eq!(
        change(
            queue,
            Kevent {
                ident: fds[0] as usize,
                filter: EVFILT_READ,
                flags: EV_ENABLE,
                udata: 10,
                ..Kevent::default()
            }
        ),
        0
    );
    assert_eq!(
        collect(queue).iter().map(|e| e.udata).collect::<Vec<_>>(),
        [10]
    );
    unsafe { close(queue, fds) };
}

#[test]
fn deleting_a_disabled_dispatch2_registration_waits_for_enable_and_acknowledges_deletion() {
    let fds = pipe();
    let queue = kqueue();
    let event = Kevent {
        ident: fds[0] as usize,
        filter: EVFILT_READ,
        flags: EV_ADD | EV_DISPATCH2,
        udata: 42,
        ..Kevent::default()
    };
    assert_eq!(change(queue, event), 0);
    unsafe { libc::write(fds[1], b"b".as_ptr().cast(), 1) };
    assert_eq!(collect(queue).len(), 1);
    assert_eq!(
        change(
            queue,
            Kevent {
                flags: EV_DELETE | EV_UDATA_SPECIFIC,
                ..event
            }
        ),
        -1
    );
    assert_eq!(crate::errno::get(), libc::EINPROGRESS);
    assert!(collect(queue).is_empty());
    assert_eq!(
        change(
            queue,
            Kevent {
                flags: EV_ENABLE | EV_UDATA_SPECIFIC,
                ..event
            }
        ),
        0
    );
    let deleted = collect(queue);
    assert_eq!(deleted.len(), 1);
    assert_eq!(
        (deleted[0].udata, deleted[0].flags, deleted[0].data),
        (42, EV_DELETE | EV_ONESHOT | EV_DISPATCH2, 0)
    );
    assert_eq!(
        change(
            queue,
            Kevent {
                flags: EV_ENABLE | EV_UDATA_SPECIFIC,
                ..event
            }
        ),
        -1
    );
    assert_eq!(crate::errno::get(), libc::ENOENT);
    unsafe { close(queue, fds) };
}

#[test]
fn a_dispatch2_oneshot_has_a_separate_final_deletion_event() {
    let fds = pipe();
    let queue = kqueue();
    let event = Kevent {
        ident: fds[0] as usize,
        filter: EVFILT_READ,
        flags: EV_ADD | EV_DISPATCH2 | EV_ONESHOT,
        udata: 99,
        ..Kevent::default()
    };
    assert_eq!(change(queue, event), 0);
    unsafe { libc::write(fds[1], b"c".as_ptr().cast(), 1) };
    let first = collect(queue);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].flags, EV_DISPATCH2 | EV_ONESHOT);
    assert!(collect(queue).is_empty());
    assert_eq!(
        change(
            queue,
            Kevent {
                flags: EV_ENABLE | EV_UDATA_SPECIFIC,
                ..event
            }
        ),
        0
    );
    let last = collect(queue);
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].flags, EV_DELETE | EV_ONESHOT | EV_DISPATCH2);
    assert!(collect(queue).is_empty());
    unsafe { close(queue, fds) };
}
