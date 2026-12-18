// Costs outside translated code: calls into system libraries, callbacks from them,
// thread-local storage, instructions that leave the translated code (cpuid, rdtsc,
// syscall) and signals.
//
// These are where Rosemary and Rosetta 2 differ most by design. Rosetta runs the
// x86-64 system libraries as translated code; Rosemary bridges imports to host
// libraries, so each import is a transition and each callback a re-entry.
#include <dlfcn.h>
#include <mach/mach_time.h>
#include <objc/message.h>
#include <objc/runtime.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdio.h>
#include <sys/mman.h>
#include <unistd.h>

#include "harness.h"

#if defined(__x86_64__)
KERNEL(rt_cpuid, "runtime", 2000000, 0, "cpuid leaf 1 (leaves translated code in most translators)") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        uint32_t eax, ebx, ecx, edx;
        __asm__ volatile("cpuid" : "=a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx) : "a"(1), "c"(0));
        a += ecx & 1;
    }
    return a;
}

KERNEL(rt_rdtsc, "runtime", 5000000, 0, "rdtsc (result discarded; only its cost)") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        uint32_t lo, hi;
        __asm__ volatile("rdtsc" : "=a"(lo), "=d"(hi));
        a += (lo | 1) != 0;
    }
    return a;
}

// A raw `syscall` instruction, as Go binaries and some anti-cheat code make.
// Darwin returns a second value in rdx, so it is clobbered too.
KERNEL(rt_raw_syscall, "runtime", 500000, 0, "raw syscall instruction: getpid (0x2000014)") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        long r;
        __asm__ volatile("syscall" : "=a"(r) : "a"(0x2000014L) : "rcx", "rdx", "r11", "memory", "cc");
        a += r > 0;
    }
    return a;
}
#endif

KERNEL(rt_getpid, "runtime", 10000000, 0, "getpid() through libc (import + syscall)") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += getpid() > 0;
    return a;
}

KERNEL(rt_libc_strlen, "runtime", 10000000, 0, "strlen of 8-40 byte strings (cheap import)") {
    static char strs[8][48];
    for (int i = 0; i < 8; i++) { memset(strs[i], 'a' + i, 8 + i * 4); strs[i][8 + i * 4] = 0; }
    size_t (*volatile len)(const char *) = strlen;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += len(strs[i & 7]);
    return a;
}

KERNEL(rt_malloc_free, "runtime", 600000, 0, "malloc/free of 16-1024 byte blocks") {
    void *slots[64] = {0};
    uint64_t a = 0, s = 3;
    for (uint64_t i = 0; i < n; i++) {
        unsigned k = i & 63;
        free(slots[k]);
        size_t sz = 16 + (xorshift(&s) & 1008);
        slots[k] = malloc(sz);
        ((uint8_t *)slots[k])[0] = (uint8_t)i;
        a += sz;
    }
    for (int k = 0; k < 64; k++) free(slots[k]);
    return a;
}

KERNEL(rt_mach_absolute_time, "runtime", 10000000, 0, "mach_absolute_time (commpage read under Rosetta)") {
    uint64_t a = 0, last = 0;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t t = mach_absolute_time();
        a += t >= last;
        last = t;
    }
    return a;
}

// Host library calling back into guest code: every comparison is a host->guest call.
static int cmp_u32(const void *a, const void *b) {
    uint32_t x = *(const uint32_t *)a, y = *(const uint32_t *)b;
    return x < y ? -1 : x > y;
}

KERNEL(rt_qsort_callback, "runtime", 600000, 0, "libc qsort of n integers with a guest comparator") {
    uint32_t *v = bench_buffer(n * 4, 31);
    qsort(v, n, 4, cmp_u32);
    uint64_t h = hash_bytes(v, n * 4);
    free(v);
    return h;
}

KERNEL(rt_bsearch_callback, "runtime", 1000000, 0, "libc bsearch in 4096 sorted integers, guest comparator") {
    uint32_t *v = malloc(4096 * 4);
    for (uint32_t i = 0; i < 4096; i++) v[i] = i * 3;
    uint64_t a = 0, s = 1;
    for (uint64_t i = 0; i < n; i++) {
        uint32_t key = (uint32_t)(xorshift(&s) % 12288);
        a += bsearch(&key, v, 4096, 4, cmp_u32) != NULL;
    }
    free(v);
    return a;
}

// `__thread` variables go through the TLV descriptor's getter on Darwin.
static __thread uint64_t tls_counter;
NOINLINE static void tls_bump(uint64_t v) { tls_counter += v; }

KERNEL(rt_tls_access, "runtime", 20000000, 0, "__thread variable read-modify-write (tlv_get_addr)") {
    tls_counter = 0;
    for (uint64_t i = 0; i < n; i++) tls_bump(i);
    return tls_counter;
}

KERNEL(rt_pthread_specific, "runtime", 20000000, 0, "pthread_getspecific/setspecific") {
    static pthread_key_t key;
    static int made;
    if (!made) { pthread_key_create(&key, NULL); made = 1; }
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        pthread_setspecific(key, (void *)(uintptr_t)(i + 1));
        a += (uintptr_t)pthread_getspecific(key);
    }
    return a;
}

// Objective-C: a host-implemented method, and a guest method reached through the
// host's objc_msgSend.
static uint64_t guest_imp(id self, SEL _cmd, uint64_t x) { (void)self; (void)_cmd; return x * 5 + 1; }

KERNEL(rt_objc_send_host, "runtime", 20000000, 0, "objc_msgSend to a runtime-implemented method (+[NSObject class])") {
    Class cls = objc_getClass("NSObject");
    SEL sel = sel_registerName("class");
    id (*send)(id, SEL) = (id(*)(id, SEL))objc_msgSend;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += (uintptr_t)send((id)cls, sel) == (uintptr_t)cls;
    return a;
}

KERNEL(rt_objc_send_guest, "runtime", 20000000, 0, "objc_msgSend to a method implemented in guest code") {
    static Class cls;
    if (!cls) {
        cls = objc_allocateClassPair(objc_getClass("NSObject"), "X86BenchObject", 0);
        class_addMethod(cls, sel_registerName("bench:"), (IMP)guest_imp, "Q@:Q");
        objc_registerClassPair(cls);
    }
    id obj = ((id(*)(id, SEL))objc_msgSend)((id)cls, sel_registerName("new"));
    SEL sel = sel_registerName("bench:");
    uint64_t (*send)(id, SEL, uint64_t) = (uint64_t(*)(id, SEL, uint64_t))objc_msgSend;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += send(obj, sel, i);
    ((void (*)(id, SEL))objc_msgSend)(obj, sel_registerName("release"));
    return a;
}

KERNEL(rt_setjmp_longjmp, "runtime", 100000, 0, "setjmp + longjmp out of a nested call") {
    static jmp_buf env;
    static volatile uint64_t depth;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        if (setjmp(env) == 0) {
            depth = i;
            longjmp(env, (int)(i & 7) + 1);
        } else {
            a += depth & 7;
        }
    }
    return a;
}

static volatile sig_atomic_t signals_seen;
static void on_usr1(int sig) { (void)sig; signals_seen++; }

KERNEL(rt_signal_raise, "runtime", 6000, 0, "raise(SIGUSR1) with a guest handler (signal delivery round trip)") {
    struct sigaction sa = {0};
    sa.sa_handler = on_usr1;
    sigaction(SIGUSR1, &sa, NULL);
    signals_seen = 0;
    for (uint64_t i = 0; i < n; i++) raise(SIGUSR1);
    signal(SIGUSR1, SIG_DFL);
    return (uint64_t)signals_seen;
}

// A fault caught by a handler that jumps out: how JVMs, Mono and some engines do
// null checks and guard pages. Expect this to fail where synchronous fault
// delivery to the guest is missing.
static sigjmp_buf fault_env;
static void on_segv(int sig) { (void)sig; siglongjmp(fault_env, 1); }

KERNEL(rt_signal_fault, "runtime", 3000, 0, "SIGSEGV from a guard page, recovered with siglongjmp") {
    long page = sysconf(_SC_PAGESIZE);
    volatile uint8_t *guard = mmap(NULL, (size_t)page, PROT_NONE, MAP_PRIVATE | MAP_ANON, -1, 0);
    struct sigaction sa = {0}, old_segv, old_bus;
    sa.sa_handler = on_segv;
    sigaction(SIGSEGV, &sa, &old_segv);
    sigaction(SIGBUS, &sa, &old_bus);
    uint64_t caught = 0;
    for (uint64_t i = 0; i < n; i++) {
        if (sigsetjmp(fault_env, 1) == 0) {
            (void)guard[i & 63];
        } else {
            caught++;
        }
    }
    sigaction(SIGSEGV, &old_segv, NULL);
    sigaction(SIGBUS, &old_bus, NULL);
    munmap((void *)guard, (size_t)page);
    return caught;
}

KERNEL(rt_mmap_munmap, "runtime", 30000, 0, "mmap, touch and munmap 64 KiB anonymous memory") {
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        uint8_t *p = mmap(NULL, 65536, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
        p[i & 65535] = (uint8_t)i;
        a += p[i & 65535];
        munmap(p, 65536);
    }
    return a;
}

KERNEL(rt_dlsym, "runtime", 30000, 0, "dlsym lookup of a libSystem symbol") {
    const char *names[4] = {"strlen", "memcpy", "pthread_self", "getpid"};
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) a += dlsym(RTLD_DEFAULT, names[i & 3]) != NULL;
    return a;
}

KERNEL(rt_snprintf, "runtime", 300000, 0, "snprintf with integer and float conversions (variadic import)") {
    char buf[128];
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) {
        int len = snprintf(buf, sizeof buf, "%llu:%08x:%.3f:%s", (unsigned long long)i, (unsigned)(i * 7), (double)i / 7.0, "x");
        a += (uint64_t)len + (uint8_t)buf[len - 2];
    }
    return a;
}
