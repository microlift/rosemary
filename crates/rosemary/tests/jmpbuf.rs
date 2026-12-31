mod common;

use common::{
    LONGJMP_FROM_HANDLER_C, build_x86_64, longjmp_across_fixture, run_guest, run_guest_with,
    run_native, setjmp_fixture,
};

const EXPECTED: &str = "\
first return
level1
level2
level3
came back with 42 (trip 1)
level1
level2
level3
came back with 1 (trip 2)
plain spelling ok
masked spelling ok
guard gg len 255 trips 2 total 43
";

#[test]
fn a_longjmp_unwinds_three_guest_frames_and_execution_continues() {
    let Some(path) = setjmp_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);

    assert_eq!(status, Some(0), "stderr: {err}");
    // The `BUG:` lines are planted after every call that must not return, so a
    // no-op `longjmp` fails here with the reason in the diff rather than as a
    // count.
    assert!(!out.contains("BUG:"), "a longjmp fell through:\n{out}");
    assert_eq!(out, EXPECTED, "stderr: {err}");
}

#[test]
fn the_translated_program_agrees_with_the_untranslated_one() {
    let Some(path) = setjmp_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let Some((native_status, native_out)) = run_native(&path) else {
        skip!("cannot run x86_64 binaries natively")
    };
    let (status, out, err) = run_guest(&path, &[]);

    assert_eq!(
        (status, out.as_str()),
        (native_status, native_out.as_str()),
        "stderr: {err}"
    );
    assert_eq!(
        native_out, EXPECTED,
        "the fixture's own expectations have drifted"
    );
}

#[test]
fn a_longjmp_of_zero_arrives_as_one() {
    // The second trip jumps with 0 and `setjmp` must report 1 - the one place
    // `longjmp` is specified to change the value it was given, and the kind of
    // detail a hand-written implementation drops.
    let Some(path) = setjmp_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (_, out, err) = run_guest(&path, &[]);
    assert!(
        out.contains("came back with 1 (trip 2)"),
        "{out:?} (stderr: {err})"
    );
}

#[test]
fn both_darwin_spellings_reach_the_same_implementation() {
    // `_setjmp`/`_longjmp` are imported as `__setjmp`/`__longjmp` and
    // `sigsetjmp`/`siglongjmp` under their own names: three import pairs, one
    // shim. A table that knew only `_setjmp` would refuse two of them by name.
    let Some(path) = setjmp_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (_, out, err) = run_guest(&path, &[]);
    assert!(out.contains("plain spelling ok"), "{out:?} (stderr: {err})");
    assert!(
        out.contains("masked spelling ok"),
        "{out:?} (stderr: {err})"
    );
}

#[test]
fn setjmp_is_never_promoted_to_an_inlined_import() {
    // `int setjmp(jmp_buf)` is an ordinary marshallable signature, so nothing
    // about its *types* keeps the lifter from inlining a call to the host's -
    // which would save arm64 callee-saved registers and the JIT's own frame,
    // and would not fault. `ImportPolicy` refuses to promote a shimmed symbol,
    // and this is that claim from the outside: the default (fast where possible)
    // and `--slow` produce the same output.
    let Some(path) = setjmp_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (fast_status, fast_out, err) = run_guest(&path, &[]);
    let (slow_status, slow_out, slow_err) = run_guest_with(&["--slow", "--emulated"], &path, &[]);

    assert_eq!(fast_status, Some(0), "stderr: {err}");
    assert_eq!(slow_status, Some(0), "stderr: {slow_err}");
    assert_eq!(fast_out, slow_out);
    assert_eq!(fast_out, EXPECTED);
}

/// The host's `qsort` is left where it stands, one deep and two, and what the
/// callbacks changed on the thread is put back.
#[test]
fn a_longjmp_out_of_a_callback_abandons_the_host_call() {
    let Some(path) = longjmp_across_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    for flags in [&["--emulated"][..], &["--slow", "--emulated"]] {
        let (status, out, err) = run_guest_with(flags, &path, &[]);
        assert_eq!(
            out, "jumped 200 times\nsorted 1 5 7 9\n",
            "{flags:?}, stderr: {err}"
        );
        assert_eq!(status, Some(0), "{flags:?}, stderr: {err}");
    }
}

const FROM_HANDLER: &str = "\
left a read with 1, blocked 0
left a read with 1, blocked 0
left a read with 1, blocked 0
jumped 200 times
blocked 1
handled 1, read 1
";

#[test]
fn a_siglongjmp_out_of_a_handler_abandons_the_call_it_interrupted() {
    let Some(path) = build_x86_64("longjmp_from_handler", LONGJMP_FROM_HANDLER_C, &[]) else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);
    assert_eq!(out, FROM_HANDLER, "stderr: {err}");
    assert_eq!(status, Some(0), "stderr: {err}");
}
