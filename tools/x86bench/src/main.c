// x86bench: microbenchmarks for comparing x86-64 translators. See ../README.md.
//
//   x86bench list                         name, group, n, features, description
//   x86bench run <name> [scale] [reps]    one cold call, then `reps` timed calls
//
// `run` prints one line the runner parses:
//   RESULT <name> cold_ns=<> median_ns=<> min_ns=<> max_ns=<> reps=<> n=<> sum=<hex>
// or `SKIP <name> <reason>`. A checksum that changes between calls is reported as
// `UNSTABLE`, since every later comparison relies on it being a pure function of n.
#include <mach-o/getsect.h>
#include <mach-o/ldsyms.h>
#include <mach/mach_time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "harness.h"

uint64_t hash_bytes(const void *p, size_t len) {
    const uint8_t *b = p;
    uint64_t h = 0xcbf29ce484222325ull;
    for (size_t i = 0; i < len; i++)
        h = (h ^ b[i]) * 0x100000001b3ull;
    return h;
}

void *bench_buffer(size_t len, uint64_t seed) {
    uint8_t *p = aligned_alloc(64, (len + 63) & ~(size_t)63);
    uint64_t s = seed | 1;
    for (size_t i = 0; i < len; i++)
        p[i] = (uint8_t)xorshift(&s);
    return p;
}

static const char *running = "?";

void bench_skip(const char *reason) {
    printf("SKIP %s %s\n", running, reason);
    exit(0);
}

static const kernel *kernels(size_t *count) {
    unsigned long size = 0;
    const uint8_t *data = getsectiondata(&_mh_execute_header, "__DATA", "__x86bench", &size);
    *count = size / sizeof(kernel);
    return (const kernel *)data;
}

#if defined(__x86_64__)
static void cpuid(uint32_t leaf, uint32_t sub, uint32_t r[4]) {
    __asm__ volatile("cpuid" : "=a"(r[0]), "=b"(r[1]), "=c"(r[2]), "=d"(r[3]) : "a"(leaf), "c"(sub));
}

static uint32_t cpu_features(void) {
    uint32_t r[4], max, f = 0;
    cpuid(0, 0, r);
    max = r[0];
    cpuid(1, 0, r);
    uint32_t ecx1 = r[2];
    if (ecx1 & (1u << 9)) f |= F_SSSE3;
    if (ecx1 & (1u << 19)) f |= F_SSE41;
    if (ecx1 & (1u << 20)) f |= F_SSE42;
    if (ecx1 & (1u << 23)) f |= F_POPCNT;
    if (ecx1 & (1u << 25)) f |= F_AES;
    if (ecx1 & (1u << 1)) f |= F_PCLMUL;
    if (ecx1 & (1u << 22)) f |= F_MOVBE;
    if (ecx1 & (1u << 29)) f |= F_F16C;
    // AVX needs the OS to save YMM state as well as the CPU bit.
    int osxsave = (ecx1 >> 27) & 1;
    if ((ecx1 & (1u << 28)) && osxsave) {
        uint32_t lo, hi;
        __asm__ volatile("xgetbv" : "=a"(lo), "=d"(hi) : "c"(0));
        if ((lo & 6) == 6) {
            f |= F_AVX;
            if (ecx1 & (1u << 12)) f |= F_FMA;
        }
    }
    if (max >= 7) {
        cpuid(7, 0, r);
        if (r[1] & (1u << 3)) f |= F_BMI1;
        if ((r[1] & (1u << 5)) && (f & F_AVX)) f |= F_AVX2;
        if (r[1] & (1u << 8)) f |= F_BMI2;
        if (r[1] & (1u << 29)) f |= F_SHA;
    }
    cpuid(0x80000000u, 0, r);
    if (r[0] >= 0x80000001u) {
        cpuid(0x80000001u, 0, r);
        if (r[2] & (1u << 5)) f |= F_LZCNT;
    }
    return f;
}
#else
static uint32_t cpu_features(void) { return 0; }
#endif

static const char *feature_names(uint32_t f) {
    static const char *names[] = {"sse4.1", "sse4.2", "popcnt", "avx", "avx2", "fma", "bmi1", "bmi2",
                                  "lzcnt", "aes", "pclmul", "sha", "f16c", "movbe", "ssse3"};
    static char buf[256];
    buf[0] = 0;
    for (unsigned i = 0; i < sizeof names / sizeof *names; i++)
        if (f & (1u << i)) {
            if (buf[0]) strcat(buf, ",");
            strcat(buf, names[i]);
        }
    return buf[0] ? buf : "-";
}

static uint64_t now_ns(void) {
    static mach_timebase_info_data_t tb;
    if (!tb.denom) mach_timebase_info(&tb);
    return mach_absolute_time() * tb.numer / tb.denom;
}

static int cmp_u64(const void *a, const void *b) {
    uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
    return x < y ? -1 : x > y;
}

int main(int argc, char **argv) {
    size_t count;
    const kernel *k = kernels(&count);
    if (argc >= 2 && !strcmp(argv[1], "list")) {
        for (size_t i = 0; i < count; i++)
            printf("%s\t%s\t%llu\t%s\t%s\n", k[i].name, k[i].group, (unsigned long long)k[i].n,
                   feature_names(k[i].features), k[i].what);
        return 0;
    }
    if (argc < 3 || strcmp(argv[1], "run")) {
        fprintf(stderr, "usage: %s list | run <name> [scale] [reps]\n", argv[0]);
        return 2;
    }
    const kernel *chosen = NULL;
    for (size_t i = 0; i < count; i++)
        if (!strcmp(k[i].name, argv[2])) chosen = &k[i];
    if (!chosen) {
        fprintf(stderr, "no kernel named %s\n", argv[2]);
        return 2;
    }
    double scale = argc > 3 ? atof(argv[3]) : 1.0;
    int reps = argc > 4 ? atoi(argv[4]) : 5;
    if (reps < 1 || reps > 1000) reps = 5;
    uint32_t missing = chosen->features & ~cpu_features();
    if (missing) {
        printf("SKIP %s needs %s\n", chosen->name, feature_names(missing));
        return 0;
    }
    running = chosen->name;
    uint64_t n = (uint64_t)(chosen->n * scale);
    if (n == 0) n = 1;

    uint64_t t0 = now_ns();
    uint64_t sum = chosen->fn(n);
    uint64_t cold = now_ns() - t0;
    uint64_t *times = calloc(reps, sizeof *times);
    int stable = 1;
    for (int r = 0; r < reps; r++) {
        t0 = now_ns();
        uint64_t s = chosen->fn(n);
        times[r] = now_ns() - t0;
        if (s != sum) stable = 0;
    }
    qsort(times, reps, sizeof *times, cmp_u64);
    printf("%s %s cold_ns=%llu median_ns=%llu min_ns=%llu max_ns=%llu reps=%d n=%llu sum=%016llx\n",
           stable ? "RESULT" : "UNSTABLE", chosen->name, (unsigned long long)cold,
           (unsigned long long)times[reps / 2], (unsigned long long)times[0],
           (unsigned long long)times[reps - 1], reps, (unsigned long long)n, (unsigned long long)sum);
    return 0;
}

KERNEL(noop, "startup", 1, 0, "does nothing: with `real`, measures process start-up and exit") {
    return n;
}
