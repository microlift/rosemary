mod common;

use common::{run_guest, set_ldt_fixture, syscall_fixture, translated_syscall_fixture};

/// `getpid` and `close` are in darwin's raw-syscall table: answered as xnu would, with CF
/// for the outcome and the guest's `errno` untouched.
#[test]
fn a_translated_guest_syscall_answers_like_xnu() {
    let Some(path) = translated_syscall_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);

    assert_eq!(status, Some(0), "stderr: {err}");
    // EBADF is 9.
    assert_eq!(
        out, "getpid 1 cf 0 close 9 cf 1 errno 77\n",
        "stderr: {err}"
    );
}

/// `write` is not in that table, so it is refused rather than answered.
#[test]
fn a_guest_syscall_stops_the_run_and_says_which_one() {
    let Some(path) = syscall_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);

    // It got as far as the `syscall` and no further: the guest was not resumed
    // past an event nothing serviced.
    assert!(out.contains("before"), "{out:?} (stderr: {err})");
    assert!(!out.contains("raw"), "the syscall was performed: {out:?}");
    assert!(!out.contains("after"), "{out:?} (stderr: {err})");
    // A refusal, not a crash: the diverted PC has to reach the run loop rather
    // than being jumped to.
    assert_eq!(status, Some(1), "stderr: {err}");
    assert!(!err.contains("SIGSEGV"), "stderr: {err}");

    // `write` is `0x2000004` on Darwin, and the number is the point: a refusal
    // that did not name the call would leave the reader to find it themselves.
    assert!(err.contains("guest syscall 0x2000004"), "stderr: {err}");
}

/// No 32-bit code can run, so both the libSystem call and its raw trap are refused
/// with the `EPERM` a system policy gives, which Wine reports and survives.
#[test]
fn set_ldt_is_refused_with_eperm() {
    let Some(path) = set_ldt_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);

    assert_eq!(status, Some(0), "stderr: {err}");
    // EPERM is 1.
    assert_eq!(out, "call -1 errno 1 raw 1 cf 1\n", "stderr: {err}");
}
