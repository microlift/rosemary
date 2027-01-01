//! The guest's floating-point environment, in the host's registers where it has them.

mod common;

use common::{build_x86_64, run_guest_env, run_native};

const STRICT: &[&str] = &["-ffp-model=strict", "-ffp-contract=off"];

/// `fma` runs in the host's libm, so it rounds as host code does. 0.7 squared rounds
/// differently upward and to nearest.
const HOST_MODES_C: &str = r#"
#include <math.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdio.h>
#include <unistd.h>
#include <xmmintrin.h>

static volatile double value = 0.7;
static double nearest;
static volatile sig_atomic_t delivered, leaked;
static volatile int stop;
static pthread_t guest;
static sigjmp_buf env;

static double in_host(void) { return fma(value, value, 0); }

static void handler(int signo) {
    if (in_host() != nearest) leaked++;
    delivered++;
}

static void fault(int signo, siginfo_t *info, void *context) { siglongjmp(env, 1); }

static void *interrupt(void *unused) {
    while (!stop) {
        pthread_kill(guest, SIGUSR1);
        usleep(100);
    }
    return 0;
}

int main(void) {
    pthread_t thread;
    struct sigaction action = {0};
    nearest = in_host();
    guest = pthread_self();
    signal(SIGUSR1, handler);
    action.sa_sigaction = fault;
    action.sa_flags = SA_SIGINFO;
    sigaction(SIGSEGV, &action, 0);
    sigaction(SIGBUS, &action, 0);

    pthread_create(&thread, 0, interrupt, 0);
    _mm_setcsr(_MM_MASK_MASK | _MM_ROUND_UP);
    while (delivered < 100) value = 0.7;
    stop = 1;
    pthread_join(thread, 0);
    _mm_setcsr(_MM_MASK_MASK);
    printf("leaked into %d handlers\n", (int)leaked);

    if (!sigsetjmp(env, 1)) {
        _mm_setcsr(_MM_MASK_MASK | _MM_ROUND_UP);
        *(volatile int *)0;
    }
    printf("leaked past a fault %d\n", in_host() != nearest);
    return 0;
}
"#;

/// The register the context shows and the one a handler leaves in it.
const FAULT_CONTEXT_C: &str = r#"
#include <signal.h>
#include <stdio.h>
#include <sys/ucontext.h>
#include <xmmintrin.h>

static volatile double one = 1, three = 3;
static unsigned seen;

static unsigned long long third(void) {
    union { double value; unsigned long long bits; } result = {one / three};
    return result.bits;
}

static void skip(int signo, siginfo_t *info, void *context) {
    mcontext_t machine = ((ucontext_t *)context)->uc_mcontext;
    seen = machine->__fs.__fpu_mxcsr;
    machine->__fs.__fpu_mxcsr = _MM_MASK_MASK | _MM_ROUND_DOWN;
    machine->__ss.__rip += 2;
}

int main(void) {
    struct sigaction action = {0};
    action.sa_sigaction = skip;
    action.sa_flags = SA_SIGINFO;
    sigaction(SIGSEGV, &action, 0);
    sigaction(SIGBUS, &action, 0);
    _mm_setcsr(_MM_MASK_MASK | _MM_ROUND_UP);
    unsigned long long up = third();
    __asm__ volatile("xorl %%eax, %%eax; movl (%%rax), %%eax" ::: "rax", "memory");
    unsigned long long down = third();
    printf("seen %x after %x up %llx down %llx\n", seen, _mm_getcsr(), up, down);
    return 0;
}
"#;

const FENV_C: &str = r#"
#include <fenv.h>
#include <setjmp.h>
#include <stdio.h>
#include <xmmintrin.h>

static void show(const char *name, int result) {
    unsigned short control;
    __asm__("fnstcw %0" : "=m"(control));
    printf("%s %x control %x mxcsr %x\n", name, result, control, _mm_getcsr());
}

int main(void) {
    static const int modes[] = {FE_DOWNWARD, FE_UPWARD, FE_TOWARDZERO, FE_TONEAREST, 1};
    static jmp_buf env;
    fenv_t saved;
    fexcept_t flags;
    for (int i = 0; i < 5; i++) {
        show("fesetround", fesetround(modes[i]));
        show("fegetround", fegetround());
    }
    for (int bit = 1; bit <= FE_ALL_EXCEPT + 1; bit <<= 1) {
        show("feraiseexcept", feraiseexcept(bit));
        show("fetestexcept", fetestexcept(FE_ALL_EXCEPT));
        show("feclearexcept", feclearexcept(bit));
        feclearexcept(FE_ALL_EXCEPT);
    }
    feraiseexcept(FE_INVALID | FE_INEXACT);
    show("fegetexceptflag", fegetexceptflag(&flags, FE_INEXACT | FE_OVERFLOW));
    printf("flags %x\n", flags);
    flags = FE_OVERFLOW | FE_INVALID;
    show("fesetexceptflag", fesetexceptflag(&flags, FE_OVERFLOW | FE_INEXACT));
    show("feholdexcept", feholdexcept(&saved));
    feraiseexcept(FE_DIVBYZERO);
    fesetround(FE_UPWARD);
    show("feupdateenv", feupdateenv(&saved));
    show("no denormals", fesetenv(FE_DFL_DISABLE_SSE_DENORMS_ENV));
    show("default", fesetenv(FE_DFL_ENV));
    if (!setjmp(env)) {
        fesetround(FE_UPWARD);
        feraiseexcept(FE_OVERFLOW);
        longjmp(env, 1);
    }
    show("longjmp", 0);
    return 0;
}
"#;

/// A flag raised before a message, which translated code sends inline, to a host method
/// that calls back a guest one that faults and is resumed.
const FAULT_IN_CALLBACK_M: &str = r#"
#import <Foundation/Foundation.h>
#include <fenv.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>

static char *page;
static volatile double one = 1, three = 3, result;

static void open_page(int signo, siginfo_t *info, void *context) {
    mprotect(page, 4096, PROT_READ | PROT_WRITE);
}

@interface Reader : NSObject
- (id)read;
@end
@implementation Reader
- (id)read { return *(volatile char *)page ? self : nil; }
@end

int main(void) {
    struct sigaction action = {0};
    Reader *reader = [Reader new];
    action.sa_sigaction = open_page;
    action.sa_flags = SA_SIGINFO;
    sigaction(SIGSEGV, &action, 0);
    sigaction(SIGBUS, &action, 0);
    page = mmap(0, 4096, PROT_READ, MAP_ANON | MAP_PRIVATE, -1, 0);
    [reader performSelector:@selector(read)];
    mprotect(page, 4096, PROT_NONE);
    feclearexcept(FE_ALL_EXCEPT);
    result = one / three;
    [reader performSelector:@selector(read)];
    printf("inexact %d\n", fetestexcept(FE_ALL_EXCEPT) == FE_INEXACT);
}
"#;

/// The guest's output under `environment`, which it must exit cleanly to give.
fn output(path: &str, environment: &str) -> String {
    let variables = [("ROSEMARY_FP_ENVIRONMENT", environment)];
    let (status, out, err) = run_guest_env(&variables, path, &[]);
    assert_eq!(status, Some(0), "{environment}: {err}");
    out
}

#[test]
fn guest_rounding_never_reaches_host_code() {
    let Some(path) = build_x86_64("fp-host-modes", HOST_MODES_C, STRICT) else {
        skip!("cannot build x86_64 fixtures")
    };
    for environment in ["emulated", "native", "afp"] {
        assert_eq!(
            output(&path, environment),
            "leaked into 0 handlers\nleaked past a fault 0\n",
            "{environment}"
        );
    }
}

#[test]
#[cfg(target_arch = "aarch64")]
fn a_fault_handler_sees_and_sets_the_live_mxcsr() {
    let Some(path) = build_x86_64("fp-fault-context", FAULT_CONTEXT_C, STRICT) else {
        skip!("cannot build x86_64 fixtures")
    };
    for environment in ["native", "afp"] {
        assert_eq!(
            output(&path, environment),
            "seen 5fa0 after 3fa0 up 3fd5555555555556 down 3fd5555555555555\n",
            "{environment}"
        );
    }
}

#[test]
#[cfg(target_arch = "aarch64")]
fn a_fault_in_a_callback_keeps_the_flags_raised_before_it() {
    let flags = [STRICT, &["-x", "objective-c", "-framework", "Foundation"]].concat();
    let Some(path) = build_x86_64("fp-callback-fault", FAULT_IN_CALLBACK_M, &flags) else {
        skip!("cannot build x86_64 fixtures")
    };
    for environment in ["native", "afp"] {
        assert_eq!(output(&path, environment), "inexact 1\n", "{environment}");
    }
}

#[test]
fn fenv_calls_act_on_the_guests_registers_as_darwins_do() {
    let Some(path) = build_x86_64("fenv", FENV_C, STRICT) else {
        skip!("cannot build x86_64 fixtures")
    };
    let Some((_, expected)) = run_native(&path) else {
        skip!("cannot run x86_64 binaries natively")
    };
    for environment in ["emulated", "native", "afp"] {
        assert_eq!(output(&path, environment), expected, "{environment}");
    }
}
