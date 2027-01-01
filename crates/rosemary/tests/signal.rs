mod common;

use common::{
    SIGNAL_C, SIGNAL_LOOPS_C, SIGNAL_LOOPS_EXPECTED, async_siginfo_fixture, build_native,
    build_x86_64, run_guest, run_guest_env, run_native, siginfo_fixture, signal_fixture,
    trap_fixture,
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

#[test]
fn an_ordinary_handler_runs_while_the_thread_waits_forever() {
    const SOURCE: &str = r#"
#include <CoreFoundation/CoreFoundation.h>
#include <dispatch/dispatch.h>
#include <objc/message.h>
#include <pthread.h>
#include <signal.h>
#include <stdlib.h>
#include <unistd.h>

static void quit(int sig) { _exit(sig == SIGTERM ? 0 : 1); }

static void *interrupt(void *waiting) {
    usleep(200000);
    pthread_kill(waiting, SIGTERM);
    sleep(5);
    _exit(2);
}

static void tick(CFRunLoopTimerRef timer, void *info) {}

int main(int argc, char **argv) {
    pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
    pthread_cond_t cond = PTHREAD_COND_INITIALIZER;
    pthread_t thread;
    signal(SIGTERM, quit);
    pthread_create(&thread, 0, interrupt, pthread_self());
    CFRunLoopAddTimer(CFRunLoopGetCurrent(),
                      CFRunLoopTimerCreate(0, CFAbsoluteTimeGetCurrent() + 1000, 0, 0, 0, tick, 0),
                      kCFRunLoopDefaultMode);
    switch (atoi(argv[1])) {
    case 0:
        pthread_mutex_lock(&mutex);
        for (;;) pthread_cond_wait(&cond, &mutex);
    case 1:
        dispatch_semaphore_wait(dispatch_semaphore_create(0), DISPATCH_TIME_FOREVER);
        break;
    case 2:
        CFRunLoopRun();
        break;
    case 3: {
        id loop = ((id (*)(id, SEL))objc_msgSend)((id)objc_getClass("NSRunLoop"),
                                                  sel_registerName("currentRunLoop"));
        ((void (*)(id, SEL))objc_msgSend)(loop, sel_registerName("run"));
    }
    }
    return 3;
}
"#;
    let flags = [
        "-framework",
        "CoreFoundation",
        "-framework",
        "Foundation",
        "-lobjc",
    ];
    let Some(path) = build_x86_64("signal_during_waits", SOURCE, &flags) else {
        skip!("cannot build x86_64 fixtures")
    };
    for (n, wait) in ["condition", "semaphore", "run loop", "message"]
        .iter()
        .enumerate()
    {
        let (status, _, err) = run_guest(&path, &[&n.to_string()]);
        assert_eq!(status, Some(0), "{wait}, stderr: {err}");
    }
}

#[test]
fn a_handler_interrupts_a_loop_that_never_leaves_translated_code() {
    let Some(path) = build_x86_64("signal_loops", SIGNAL_LOOPS_C, &["-O1"]) else {
        skip!("cannot build x86_64 fixtures")
    };
    for tiers in ["0", "1"] {
        let env = [("ROSEMARY_NO_JIT_TIERS", tiers)];
        let (status, out, err) = run_guest_env(&env, &path, &[]);
        assert_eq!(out, SIGNAL_LOOPS_EXPECTED, "{tiers}: {err}");
        assert_eq!(status, Some(0), "{tiers}: {err}");
    }
}

/// Faulting loads and stores in translated code: what the handler is told, what it can
/// change, a Mono-style call on the way back, a fault mid-loop and `siglongjmp` out.
const FAULT_C: &str = r#"
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/ucontext.h>
#include <unistd.h>

extern char load_at[], load_after[], store_at[], store_after[], call_at[], call_after[];
static char *at;
static char *resume;
static char *base;
static int redirect;
static sigjmp_buf out;
static uint64_t rsp_before;

static void landed(long x) { printf("landed %ld\n", x); }

static void fixup(int sig, siginfo_t *info, void *raw) {
    _STRUCT_MCONTEXT64 *mc = ((ucontext_t *)raw)->uc_mcontext;
    printf("signal %d %d code %d addr %lx rip %ld trapno %d err %x faultvaddr %llx\n", sig,
           info->si_signo, info->si_code, (unsigned long)((char *)info->si_addr - base),
           (long)((char *)mc->__ss.__rip - at), mc->__es.__trapno, mc->__es.__err,
           (unsigned long long)((char *)mc->__es.__faultvaddr - base));
    printf("rbx %llx r12 %llx r13 %llx r14 %llx r15 %llx rsp %lld rbp-rsp %lld xmm6 %x\n",
           mc->__ss.__rbx, mc->__ss.__r12, mc->__ss.__r13, mc->__ss.__r14, mc->__ss.__r15,
           (long long)(mc->__ss.__rsp - rsp_before), (long long)(mc->__ss.__rbp - mc->__ss.__rsp),
           *(unsigned *)&mc->__fs.__fpu_xmm6);
    mc->__ss.__rbx = 0x77;
    if (redirect) {
        /* As Mono does: call a function on the way back. */
        mc->__ss.__rsp -= 8;
        *(uint64_t *)mc->__ss.__rsp = (uint64_t)resume;
        mc->__ss.__rdi = 42;
        mc->__ss.__rip = (uint64_t)landed;
    } else {
        mc->__ss.__rip = (uint64_t)resume;
    }
}

static void leave(int sig, siginfo_t *info, void *raw) {
    (void)info, (void)raw;
    siglongjmp(out, sig);
}

/* The registers are read after the fault, so they are live across it. */
#define FAULT(label, after, insn, ptr) ({ \
    unsigned long long rbx, sum; \
    __asm__ volatile("mov %%rsp, %2\n mov $0x22, %%rbx\n mov $0x44, %%r12\n lea 0x11(%%rbx), %%r13\n" \
        " mov $0x55, %%r14d\n mov $0x66, %%r15\n movd %%r14d, %%xmm6\n" \
        " .globl _" label "\n_" label ": " insn "\n .globl _" after "\n_" after ":\n" \
        " mov %%r12, %%rcx\n add %%r13, %%rcx\n add %%r14, %%rcx\n add %%r15, %%rcx\n" \
        " movd %%xmm6, %%edx\n add %%rdx, %%rcx\n" \
        : "=b"(rbx), "+a"(ptr), "=m"(rsp_before), "=c"(sum) :: "rdx", "rsi", "rdi", "r8", \
          "r9", "r10", "r11", "r12", "r13", "r14", "r15", "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", \
          "xmm5", "xmm6", "xmm7", "xmm8", "xmm9", "xmm10", "xmm11", "xmm12", "xmm13", "xmm14", \
          "xmm15", "cc", "memory"); \
    printf("after: rbx %llx sum %llx\n", rbx, sum); })

__attribute__((noinline)) static long sum(volatile long *p, long n) {
    long s = 0;
    for (long i = 0; i < n; i++) s += p[i] * 3 + i;
    return s;
}

static void loop_fault(int sig, siginfo_t *info, void *raw) {
    _STRUCT_MCONTEXT64 *mc = ((ucontext_t *)raw)->uc_mcontext;
    printf("loop: signal %d rip %ld", sig, (long)((char *)mc->__ss.__rip - (char *)sum));
    /* Only what the loop still needs: a dead register holds whatever it last did. */
    printf(" rax %llx rcx %lld rdx %llx rsi %llx r9 %llx", mc->__ss.__rax, (long long)mc->__ss.__rcx,
           mc->__ss.__rdx, mc->__ss.__rsi, mc->__ss.__r9);
    printf("\n");
    siglongjmp(out, sig);
}

int main(void) {
    setvbuf(stdout, 0, _IONBF, 0);
    struct sigaction sa = { 0 };
    sa.sa_sigaction = fixup;
    sa.sa_flags = SA_SIGINFO;
    sigaction(SIGSEGV, &sa, 0);
    sigaction(SIGBUS, &sa, 0);

    at = load_at, resume = load_after;
    void *p0 = 0;
    FAULT("load_at", "load_after", "mov 0x10(%%rax), %%rcx", p0);

    long page = sysconf(_SC_PAGESIZE);
    char *ro = mmap(0, page, PROT_READ, MAP_PRIVATE | MAP_ANON, -1, 0);
    at = store_at, resume = store_after, base = ro;
    FAULT("store_at", "store_after", "movl $1, 8(%%rax)", ro);
    base = 0;

    at = call_at, resume = call_after, redirect = 1;
    void *p30 = (void *)0x30;
    FAULT("call_at", "call_after", "addq $1, (%%rax)", p30);
    redirect = 0;

    sa.sa_sigaction = loop_fault;
    sigaction(SIGBUS, &sa, 0);
    /* The larger of the two hosts' pages, so both fault at the same element. */
    const long region = 16384;
    char *two = mmap(0, 2 * region, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
    for (long i = 0; i < region / 8; i++) ((long *)two)[i] = i;
    /* Not unmapped: another thread could map something there before the loop does. */
    mprotect(two + region, region, PROT_NONE);
    if (!sigsetjmp(out, 1)) printf("sum %ld\n", sum((long *)two, region / 4));

    sa.sa_sigaction = leave;
    sigaction(SIGSEGV, &sa, 0);
    for (volatile int i = 0; i < 3; i++)
        if (!sigsetjmp(out, 1)) *(volatile int *)8 = i;
    sigset_t now;
    sigprocmask(0, 0, &now);
    printf("left: blocked %d\n", sigismember(&now, SIGSEGV));
    return 0;
}
"#;

/// Build [`FAULT_C`] once for every test that runs it.
fn fault_fixture() -> Option<String> {
    static BUILT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| build_x86_64("fault", FAULT_C, &["-O1"]))
        .clone()
}

const FAULT_EXPECTED: &str = "\
signal 11 11 code 1 addr 10 rip 0 trapno 14 err 4 faultvaddr 10
rbx 22 r12 44 r13 33 r14 55 r15 66 rsp 0 rbp-rsp 80 xmm6 55
after: rbx 77 sum 187
signal 10 10 code 2 addr 8 rip 0 trapno 14 err 6 faultvaddr 8
rbx 22 r12 44 r13 33 r14 55 r15 66 rsp 0 rbp-rsp 80 xmm6 55
after: rbx 77 sum 187
signal 11 11 code 1 addr 30 rip 0 trapno 14 err 4 faultvaddr 30
rbx 22 r12 44 r13 33 r14 55 r15 66 rsp 0 rbp-rsp 80 xmm6 55
landed 42
after: rbx 77 sum 187
loop: signal 10 rip 35 rax 7ff000 rcx -2047 rdx 800 rsi 1000 r9 7ff000
left: blocked 0
";

#[test]
fn a_fault_in_translated_code_enters_the_guests_handler_with_its_registers() {
    let Some(path) = fault_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    // Both tiers: optimized code keeps fewer values where the unoptimized code did.
    for tiers in ["0", "1"] {
        let (status, out, err) = run_guest_env(&[("ROSEMARY_NO_JIT_TIERS", tiers)], &path, &[]);
        assert_eq!(status, Some(0), "no tiers {tiers}, stderr: {err}");
        assert_eq!(out, FAULT_EXPECTED, "no tiers {tiers}, stderr: {err}");
    }
    if let Some(native) = run_native(&path) {
        assert_eq!(native, (Some(0), FAULT_EXPECTED.to_string()));
    }
}

#[test]
fn a_fault_with_no_recorded_registers_still_crashes() {
    let Some(path) = fault_fixture() else {
        skip!("cannot build x86_64 fixtures")
    };
    let (status, out, err) = run_guest_env(&[("ROSEMARY_NO_FAULT_STATES", "1")], &path, &[]);
    assert_ne!(status, Some(0));
    assert_eq!(out, "", "stderr: {err}");
    assert!(err.contains("rosemary: fault: SIGSEGV"), "stderr: {err}");
}
