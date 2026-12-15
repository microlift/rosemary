mod common;

use common::{
    SIGNAL_C, async_siginfo_fixture, build_native, build_x86_64, run_guest, run_native,
    siginfo_fixture, signal_fixture, trap_fixture,
};

const EXPECTED: &str = "\
layout 16 4
previous was default 1
handler saw 30
saved is mine 1
handler saw 30
old was default 1
handler saw 31
queried is mine 1
hits 3
";

#[test]
fn the_kernel_calls_a_guest_handler_through_both_installers() {
    let Some(path) = signal_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);

    assert_eq!(status, Some(0), "stderr: {err}");
    assert_eq!(out, EXPECTED, "stderr: {err}");
}

#[test]
fn a_saved_disposition_is_the_guests_own_function_and_not_a_thunk() {
    // `saved is mine 1` is the whole claim: the guest compared what `signal`
    // returned against its own function. A runtime that handed back the arm64
    // trampoline would print 0 here and would install *that* on the next line.
    let Some(path) = signal_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (_, out, err) = run_guest(&path, &[]);

    assert!(out.contains("saved is mine 1"), "{out:?} (stderr: {err})");
    assert!(out.contains("queried is mine 1"), "{out:?} (stderr: {err})");
}

#[test]
fn sig_ign_is_installed_as_a_disposition_and_not_as_a_handler() {
    // Three raises, two handler lines: the middle one lands while `SIG_IGN` is
    // installed. A `SIG_IGN` wrapped in a thunk would make it three, and every
    // other assertion here would still pass.
    let Some(path) = signal_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (_, out, err) = run_guest(&path, &[]);

    assert_eq!(
        out.matches("handler saw 30").count(),
        2,
        "{out:?} (stderr: {err})"
    );
    assert!(out.contains("hits 3"), "{out:?} (stderr: {err})");
}

#[test]
fn the_two_architectures_lay_struct_sigaction_out_the_same_way() {
    // `sigaction`'s struct is passed to the host by copying sixteen bytes the
    // guest wrote. That is only sound because the layout is identical on both
    // architectures - so the same source is compiled for the *host* and run,
    // and its whole output must match the translated x86_64 build's. The first
    // line is the sizes; the rest is the behaviour they enable.
    let Some(guest) = signal_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let Some(native) = build_native("signals_native", SIGNAL_C) else {
        skip!("cannot build for the host")
    };
    let Some((_, native_out)) = run_native(&native) else {
        skip!("cannot run the host build")
    };
    let (_, guest_out, err) = run_guest(&guest, &[]);

    assert_eq!(guest_out, native_out, "stderr: {err}");
    assert_eq!(
        native_out, EXPECTED,
        "the fixture's own expectations have drifted"
    );
}

#[test]
fn the_untranslated_binary_agrees_line_for_line() {
    let Some(path) = signal_fixture() else {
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
}

#[test]
fn a_synchronous_signal_sent_by_raise_takes_the_default_disposition() {
    // The boundary. An SA_SIGINFO handler for a signal an instruction raises is
    // recorded and not installed, and runs only for a guest `ud2` or `int3`.
    //
    // The installation succeeds, because refusing it kills a program during
    // start-up for a handler a run that never faults never calls. What must not
    // happen is *delivery*: the default disposition takes the raised signal.
    let Some(path) = siginfo_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);

    assert_ne!(
        status,
        Some(0),
        "SA_SIGINFO should not silently work: {out}"
    );
    assert!(
        err.contains("sigaction"),
        "the diagnostic should name the symbol: {err}"
    );
    assert!(
        err.contains("ucontext"),
        "the diagnostic should give the reason: {err}"
    );
    assert!(
        !out.contains("detailed"),
        "the handler must not have run: {out}"
    );
    assert!(
        !out.contains("done"),
        "the raised signal must not have been swallowed: {out}"
    );
}

#[test]
fn an_asynchronous_sa_siginfo_handler_sees_and_edits_the_interrupted_registers() {
    let Some(path) = async_siginfo_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);
    assert_eq!(status, Some(0), "stderr: {err}");
    assert_eq!(
        out,
        "oldact 1 flags 43\n\
         blocked: handled 1 signal 30 30 on_alt 1 near 1\n\
         read 1 x\n\
         running: handled 100\n\
         edited rbx 42, left blocked 1\n\
         signal returned guest handler 1\n",
        "stderr: {err}"
    );
}

const TRAP_EXPECTED: &str = "\
queried is mine 1 flags 41
queried is mine 1 flags 41
signal 4 4 code 1 addr 0 rip 0 trapno 6
rbx 22 r12 44 xmm7 22 carry 1 on_alt 1 masked 0 blocked 1
after: rbx 77 xmm7 22
signal 5 5 code 1 addr 1 rip 1 trapno 3
rbx 22 r12 44 xmm7 22 carry 1 on_alt 0 masked 0 blocked 1
after: rbx 77 xmm7 22
signal 8 8 code 7 addr 0 rip 0 trapno 0
rbx 22 r12 44 xmm7 22 carry 1 on_alt 0 masked 0 blocked 1
after: rbx 77 xmm7 22
signal 8 8 code 7 addr 0 rip 0 trapno 0
rbx 22 r12 44 xmm7 22 carry 1 on_alt 0 masked 0 blocked 1
after: rbx 77 xmm7 22
signal 4 4 code 1 addr 0 rip 0 trapno 6
rbx 22 r12 44 xmm7 22 carry 1 on_alt 0 masked 0 blocked 1
after: rbx 77 xmm7 22
reset 0
previous is mine 1
saving the mask: left blocked 0
setjmp: blocked 1
_setjmp: blocked 0
";

#[test]
fn a_trapping_instruction_enters_the_guests_handler_with_its_registers() {
    let Some(path) = trap_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);
    assert_eq!(status, Some(0), "stderr: {err}");
    assert_eq!(out, TRAP_EXPECTED, "stderr: {err}");

    if let Some(native) = run_native(&path) {
        assert_eq!(native, (Some(0), TRAP_EXPECTED.to_string()));
    }
}

#[test]
fn an_ignored_breakpoint_is_stepped_over_and_an_unhandled_one_is_named() {
    // Not compared with Rosetta, which takes an ignored one again forever.
    const SOURCE: &str = r#"
#include <signal.h>
#include <stdio.h>
int main(void) {
    signal(SIGTRAP, SIG_IGN);
    __asm__ volatile("int3");
    puts("stepped over");
    fflush(stdout);
    signal(SIGTRAP, SIG_DFL);
    __asm__ volatile("int3");
    puts("not reached");
}
"#;
    let Some(path) = build_x86_64("ignored_trap", SOURCE, &[]) else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);
    assert_ne!(status, Some(0));
    assert_eq!(out, "stepped over\n", "stderr: {err}");
    assert!(err.contains("breakpoint"), "stderr: {err}");
}

#[test]
fn a_one_shot_handler_takes_one_divide_error() {
    // The second is told by what it does: under Rosetta `sigaction` still reports a
    // handler that has been reset.
    const SOURCE: &str = r#"
#include <signal.h>
#include <stdio.h>
#include <sys/ucontext.h>
static void skip(int sig, siginfo_t *info, void *raw) {
    ((ucontext_t *)raw)->uc_mcontext->__ss.__rip += 2;
}
static void divide(void) {
    __asm__ volatile("xor %%ecx, %%ecx\n xor %%edx, %%edx\n divl %%ecx" ::: "eax", "ecx", "edx", "cc");
}
int main(void) {
    struct sigaction sa = { .sa_sigaction = skip, .sa_flags = SA_SIGINFO | SA_RESETHAND };
    sigaction(SIGFPE, &sa, 0);
    divide();
    puts("once");
    fflush(stdout);
    divide();
    puts("twice");
}
"#;
    let Some(path) = build_x86_64("one_shot", SOURCE, &[]) else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest(&path, &[]);
    assert_ne!(status, Some(0));
    assert_eq!(out, "once\n", "stderr: {err}");
    assert!(err.contains("divide-error"), "stderr: {err}");
}

#[test]
fn a_joining_thread_handles_a_signal_before_the_worker_exits() {
    const SOURCE: &str = r#"
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <unistd.h>

static _Atomic int handled;

static void mark(int signo, siginfo_t *info, void *ctx) {
    atomic_store(&handled, 1);
}

static void *worker(void *joining) {
    usleep(200000);
    if (pthread_kill(joining, SIGUSR1))
        return (void *)1;
    for (int i = 0; i < 200 && !atomic_load(&handled); i++)
        usleep(10000);
    return atomic_load(&handled) ? NULL : (void *)2;
}

int main(void) {
    struct sigaction act = { .sa_sigaction = mark, .sa_flags = SA_SIGINFO };
    pthread_t thread;
    void *result;
    if (sigaction(SIGUSR1, &act, NULL) ||
        pthread_create(&thread, NULL, worker, pthread_self()) ||
        pthread_join(thread, &result))
        return 3;
    return (int)(long)result;
}
"#;
    let Some(path) = build_x86_64("signal_during_join", SOURCE, &["-O1"]) else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, _, err) = run_guest(&path, &[]);
    assert_eq!(status, Some(0), "stderr: {err}");
}
