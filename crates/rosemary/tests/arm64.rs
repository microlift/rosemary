//! arm64 guests under emulation, against the same source built for the host.

mod common;

use common::{
    SIGNAL_LOOPS_C, SIGNAL_LOOPS_EXPECTED, build_arm64, build_native_with, driver_command,
    host_macho, run_guest_with, run_native_with,
};

const TRANSLATED: &str = "--emulated=arm64-strict";

/// In an order of their own, as threads print them in any.
fn lines(out: &str) -> Vec<&str> {
    let mut lines: Vec<_> = out.lines().collect();
    lines.sort_unstable();
    lines
}

/// `source` prints the same, and exits the same, translated as it does natively,
/// with its imports called from translated code and with every one marshalled.
fn agrees_with_the_host(name: &str, source: &str, flags: &[&str], args: &[&str]) {
    let Some(guest) = build_arm64(&format!("{name}_arm64"), source, flags) else {
        skip!("cannot build arm64 fixtures")
    };
    let Some(native) = build_native_with(&format!("{name}_arm64_native"), source, flags) else {
        skip!("cannot build for the host")
    };
    let Some((status, out)) = run_native_with(&native, args) else {
        skip!("cannot run the host build")
    };
    for flags in [&[TRANSLATED][..], &["--slow", TRANSLATED]] {
        let (guest_status, guest_out, err) = run_guest_with(flags, &guest, args);
        assert_eq!(lines(&guest_out), lines(&out), "{flags:?}, stderr: {err}");
        assert_eq!(guest_status, status, "{flags:?}, stderr: {err}");
    }
}

/// Everything Apple's convention does with arguments that x86-64's does not: anonymous
/// ones on the stack, narrow ones packed there, homogeneous aggregates in vector
/// registers, and large results through `x8`.
const CONVENTION_C: &str = r#"
#include <dirent.h>
#include <fcntl.h>
#include <math.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

typedef struct { double x, y, w, h; } Rect;
typedef struct { long a, b, c; } Large;
typedef struct { char c; float f; } Small;

static __attribute__((noinline)) Rect inset(Rect r, double by) {
    return (Rect){r.x + by, r.y + by, r.w - 2 * by, r.h - 2 * by};
}
static __attribute__((noinline)) Large make(long a, Large l) {
    return (Large){a + l.a, a + l.b, a + l.c};
}
static __attribute__((noinline)) int packed(int a, int b, int c, int d, int e, int f, int g,
                                            int h, char i, short j, char k, Small s) {
    return a + b + c + d + e + f + g + h + i * 10 + j * 100 + k * 1000 + s.c + (int)s.f;
}
static double sum(int n, ...) {
    double total = 0;
    va_list list;
    va_start(list, n);
    while (n--) total += va_arg(list, double) + va_arg(list, int);
    va_end(list);
    return total;
}

int main(int argc, char **argv) {
    if (argc > 2) {
        printf("%s %s %s\n", argv[1], argv[2], getenv("ONLY"));
        return argc;
    }
    Rect r = inset((Rect){1, 2, 30, 40}, 0.5);
    Large l = make(1, (Large){2, 3, 4});
    printf("%g %g %g %g, %ld %ld %ld\n", r.x, r.y, r.w, r.h, l.a, l.b, l.c);
    printf("%d %g\n", packed(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, (Small){12, 13}),
           sum(3, 0.5, 1, 1.5, 2, 2.5, 3));

    char path[] = "/tmp/rosemary-arm64-XXXXXX";
    close(mkstemp(path));
    unlink(path);
    int fd = open(path, O_CREAT | O_RDWR | O_APPEND, 0640);
    struct stat st;
    fstat(fd, &st);
    printf("mode %o\n", st.st_mode & 0777);
    int copy = fcntl(fd, F_DUPFD, 100);
    fcntl(copy, F_SETFD, FD_CLOEXEC);
    printf("%d %d %d\n", copy >= 100, fcntl(copy, F_GETFD), !!(fcntl(fd, F_GETFL) & O_APPEND));
    unlink(path);

    DIR *root = opendir("/");
    int usr = 0;
    for (struct dirent *entry; (entry = readdir(root));) usr += !strcmp(entry->d_name, "usr");
    closedir(root);
    printf("usr %d, sin %.6f\n", usr, sin(1));

    fflush(stdout);
    if (!fork()) {
        char *env[] = {"ONLY=this", 0};
        execle(argv[0], argv[0], "exec", "again", (char *)0, env);
        _exit(1);
    }
    int status;
    wait(&status);
    printf("child %d\n", WEXITSTATUS(status));
    return 0;
}
"#;

#[test]
fn apples_calling_convention_reaches_the_host() {
    agrees_with_the_host("convention", CONVENTION_C, &["-O1"], &[]);
}

#[test]
fn libc_calls_and_an_exit_handler_agree() {
    agrees_with_the_host("hello", common::HELLO_C, &[], &["there"]);
}

#[test]
fn a_guest_comparator_is_called_back() {
    agrees_with_the_host("qsort", common::QSORT_C, &[], &[]);
}

#[test]
fn initializers_and_terminators_run_in_order() {
    agrees_with_the_host("ctor", common::CTOR_C, &[], &[]);
    agrees_with_the_host("dtor", common::DTOR_C, &[], &[]);
}

#[test]
fn threads_have_their_own_errno_and_thread_locals() {
    agrees_with_the_host("threads", common::THREAD_C, &[], &[]);
    agrees_with_the_host("errno", common::ERRNO_C, &[], &[]);
    agrees_with_the_host("tls", common::TLS_C, &[], &[]);
}

#[test]
fn a_longjmp_restores_the_callee_saved_registers() {
    agrees_with_the_host("setjmp", common::SETJMP_C, &["-O1"], &[]);
}

#[test]
fn a_longjmp_abandons_the_host_call_it_leaves() {
    agrees_with_the_host("longjmp_across", common::LONGJMP_ACROSS_C, &[], &[]);
    agrees_with_the_host(
        "longjmp_from_handler",
        common::LONGJMP_FROM_HANDLER_C,
        &[],
        &[],
    );
}

#[test]
fn a_va_list_is_walked_as_a_pointer_to_the_stack() {
    agrees_with_the_host("valist", common::VALIST_C, &[], &[]);
}

#[test]
fn a_guest_handler_is_installed_and_given_back() {
    agrees_with_the_host("signal", common::SIGNAL_C, &[], &[]);
}

/// Unblocking inside sigprocmask interrupts the host, outside a guest region.
/// The VM must deliver the pending signal on the guest's alternate stack.
#[test]
fn a_pending_sigchld_reaches_a_one_argument_handler_on_the_guest_stack() {
    const SOURCE: &str = r#"
#include <pthread.h>
#include <signal.h>
#include <stdint.h>

static char stack[SIGSTKSZ];
static volatile sig_atomic_t handled;

static void note(int sig) {
    char local;
    handled = sig == SIGCHLD && (uintptr_t)&local - (uintptr_t)stack < sizeof(stack);
}

int main(void) {
    stack_t alt = {.ss_sp = stack, .ss_size = sizeof(stack)};
    struct sigaction action = {.sa_handler = note, .sa_flags = SA_ONSTACK}, old;
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGCHLD);
    if (sigaltstack(&alt, 0) || sigaction(SIGCHLD, &action, 0) ||
        sigprocmask(SIG_BLOCK, &set, 0) || pthread_kill(pthread_self(), SIGCHLD) || handled)
        return 1;
    if (sigprocmask(SIG_UNBLOCK, &set, 0) || !handled)
        return 2;
    if (sigaction(SIGCHLD, 0, &old) || old.sa_flags != SA_ONSTACK || old.sa_handler != note)
        return 3;
    return 0;
}
"#;
    let Some(guest) = build_arm64("pending_sigchld_arm64", SOURCE, &["-O1"]) else {
        skip!("cannot build arm64 fixtures")
    };
    let (status, _, err) = run_guest_with(&[TRANSLATED], &guest, &[]);
    assert_eq!(status, Some(0), "stderr: {err}");
}

#[test]
fn a_return_out_of_a_region_needs_no_block_linking() {
    const SOURCE: &str = r#"
#include <stdio.h>
__attribute__((noinline)) static int depth(int n) { return n ? depth(n - 1) + 1 : 0; }
int main(int argc, char **argv) { printf("%d\n", depth(argc + 9)); }
"#;
    let Some(guest) = build_arm64("unlinked_return_arm64", SOURCE, &["-O0"]) else {
        skip!("cannot build arm64 fixtures")
    };
    let (status, out, err) = common::run_guest_env(&[("ROSEMARY_NO_BLOCK_LINK", "1")], &guest, &[]);
    assert_eq!((status, out.as_str()), (Some(0), "10\n"), "stderr: {err}");
}

#[test]
fn a_block_is_called_from_the_host() {
    agrees_with_the_host("block", common::BLOCK_C, &["-fblocks"], &[]);
}

#[test]
fn a_hot_send_still_reaches_what_the_runtime_would() {
    agrees_with_the_host(
        "objc_hot_sends",
        common::OBJC_HOT_SENDS_M,
        common::OBJC_HOT_SENDS_FLAGS,
        &[],
    );
}

#[test]
fn an_exception_unwinds_guest_frames() {
    agrees_with_the_host(
        "exceptions",
        common::EXCEPTIONS_CPP,
        &["-x", "c++", "-std=c++17", "-lc++"],
        &[],
    );
}

/// A handler reads the registers it interrupted and changes them: `x19` in a call
/// that raises, and the PC at a `brk`, which would otherwise be run again.
const REGISTERS_C: &str = r#"
#include <signal.h>
#include <stdio.h>
#include <sys/ucontext.h>
#include <unistd.h>

static long seen;

static void change(int sig, siginfo_t *info, void *raw) {
    _STRUCT_MCONTEXT64 *machine = ((ucontext_t *)raw)->uc_mcontext;
    seen = machine->__ss.__x[19];
    machine->__ss.__x[19] = 42;
    if (sig == SIGTRAP) __darwin_arm_thread_state64_set_pc_fptr(
        machine->__ss, (char *)__darwin_arm_thread_state64_get_pc(machine->__ss) + 4);
}

int main(void) {
    struct sigaction action = {.sa_sigaction = change, .sa_flags = SA_SIGINFO};
    sigaction(SIGUSR1, &action, 0);
    sigaction(SIGTRAP, &action, 0);

    register long kept asm("x19") = 7;
    register long pid asm("x0") = getpid();
    register long sig asm("x1") = SIGUSR1;
    asm volatile("bl _kill" : "+r"(kept), "+r"(pid), "+r"(sig) : :
                 "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13",
                 "x14", "x15", "x16", "x17", "x30", "cc", "memory",
                 "v0", "v1", "v2", "v3", "v4", "v5", "v6", "v7", "v16", "v17", "v18", "v19",
                 "v20", "v21", "v22", "v23", "v24", "v25", "v26", "v27", "v28", "v29", "v30", "v31");
    long after = kept;
    printf("%ld -> %ld\n", seen, after);

    kept = 8;
    asm volatile("brk #1" : "+r"(kept) : : "memory");
    after = kept;
    printf("%ld -> %ld\n", seen, after);
    return 0;
}
"#;

#[test]
fn a_handler_sees_and_changes_the_registers_it_interrupted() {
    let Some(guest) = build_arm64("registers_arm64", REGISTERS_C, &["-O1"]) else {
        skip!("cannot build arm64 fixtures")
    };
    let (status, out, err) = run_guest_with(&[TRANSLATED], &guest, &[]);
    assert_eq!(out, "7 -> 42\n8 -> 42\n", "stderr: {err}");
    assert_eq!(status, Some(0), "stderr: {err}");
}

#[test]
fn a_handler_interrupts_a_loop_that_never_leaves_translated_code() {
    let Some(guest) = build_arm64("signal_loops_arm64", SIGNAL_LOOPS_C, &["-O1"]) else {
        skip!("cannot build arm64 fixtures")
    };
    let (status, out, err) = run_guest_with(&[TRANSLATED], &guest, &[]);
    assert_eq!(out, SIGNAL_LOOPS_EXPECTED, "stderr: {err}");
    assert_eq!(status, Some(0), "stderr: {err}");
}

/// The programs a Mac ships, whose slice is `arm64e`: signed pointers and all.
#[test]
fn system_programs_agree_with_the_host() {
    let programs: [(&str, &[&str]); 7] = [
        ("/usr/bin/uname", &["-sm"]),
        (
            "/bin/bash",
            &[
                "-c",
                "f() { echo $(($1 * 7)) | tr 0-9 a-j; }; f 6; echo ${BASH_VERSION%%.*}; exit 3",
            ],
        ),
        (
            "/bin/zsh",
            &[
                "-fc",
                "a=(c a b); print ${(oj:,:)a} $((2 ** 0.5)); print /et*/shells",
            ],
        ),
        ("/bin/ls", &["-ln", "/etc/shells", "/etc/protocols"]),
        ("/usr/bin/sort", &["-r", "/etc/shells"]),
        ("/usr/bin/diff", &["/etc/shells", "/etc/protocols"]),
        ("/usr/bin/bc", &["-e", "scale=20; 4*a(1)", "-l"]),
    ];
    for (program, args) in programs {
        if !host_macho(program) || !cfg!(target_arch = "aarch64") {
            skip!("{program} is not a Mach-O program this host runs as arm64")
        }
        let native = run_native_with(program, args).expect("runs natively");
        let out = driver_command()
            // Without a prefix, whose files are not the host's.
            .env("ROSEMARY_PREFIX", "off")
            .args(["run", TRANSLATED, program])
            .args(args)
            .output()
            .expect("running the driver");
        let err = String::from_utf8_lossy(&out.stderr);
        let translated = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(
            (out.status.code(), translated),
            native,
            "{program}, stderr: {err}"
        );
    }
}

#[test]
fn a_long_double_is_a_double() {
    const SOURCE: &str = r#"
#include <math.h>
#include <stdio.h>
#include <stdlib.h>

int main(int argc, char **argv) {
    struct { long double value; long after; } out = {0, -1};
    int exponent;
    sscanf("2.5", "%Lf", &out.value);
    printf("%Lf %La %d %ld\n", out.value, out.value, 7, out.after);
    long double x = strtold("0.75", 0) + argc;
    printf("%Lg %Lg %Lg", powl(x, 2), fmal(x, x, x), ldexpl(x, 3));
    printf(" %Lg", frexpl(x, &exponent));
    printf(" %d\n", exponent);
}
"#;
    agrees_with_the_host("long_double", SOURCE, &["-O1", "-fno-builtin"], &[]);
}

#[test]
fn a_guest_is_not_told_it_is_translated() {
    const SOURCE: &str = r#"
#include <stdio.h>
#include <sys/sysctl.h>

int main(void) {
    int translated = -1;
    size_t size = sizeof(translated);
    int result = sysctlbyname("sysctl.proc_translated", &translated, &size, 0, 0);
    printf("%d %d\n", result, translated);
}
"#;
    let Some(guest) = build_arm64("translated_arm64", SOURCE, &[]) else {
        skip!("cannot build arm64 fixtures")
    };
    let (_, out, err) = run_guest_with(&[TRANSLATED], &guest, &[]);
    assert_eq!(out, "0 0\n", "stderr: {err}");
}
