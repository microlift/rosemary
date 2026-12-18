// Shared definitions for the x86bench kernels. See ../README.md.
//
// A kernel is `uint64_t fn(uint64_t n)`: it does `n` units of work and returns a
// checksum that depends on all of it, so the compiler cannot drop the work and a
// translator that computes something different is caught. The same `n` must give
// the same checksum under every engine.
#ifndef X86BENCH_HARNESS_H
#define X86BENCH_HARNESS_H

#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

// CPU features a kernel needs; checked with CPUID before it runs, so a kernel the
// translator's CPUID does not advertise is skipped rather than run into a SIGILL.
enum {
    F_SSE41 = 1u << 0,
    F_SSE42 = 1u << 1,
    F_POPCNT = 1u << 2,
    F_AVX = 1u << 3,
    F_AVX2 = 1u << 4,
    F_FMA = 1u << 5,
    F_BMI1 = 1u << 6,
    F_BMI2 = 1u << 7,
    F_LZCNT = 1u << 8,
    F_AES = 1u << 9,
    F_PCLMUL = 1u << 10,
    F_SHA = 1u << 11,
    F_F16C = 1u << 12,
    F_MOVBE = 1u << 13,
    F_SSSE3 = 1u << 14,
};

typedef struct {
    const char *name;
    const char *group;
    const char *what;
    uint64_t (*fn)(uint64_t n);
    uint64_t n;
    uint32_t features;
} kernel;

// Kernels register themselves in a Mach-O section, so adding one is one place.
#define KERNEL(name_, group_, n_, features_, what_)                                     \
    static uint64_t k_##name_(uint64_t n);                                              \
    __attribute__((used, section("__DATA,__x86bench"))) static const kernel kd_##name_ = \
        {#name_, group_, what_, k_##name_, n_, features_};                              \
    static uint64_t k_##name_(uint64_t n)

// A kernel compiled for an instruction-set extension the baseline target lacks.
#define KERNEL_T(name_, group_, n_, features_, target_, what_)                          \
    __attribute__((target(target_))) static uint64_t k_##name_(uint64_t n);             \
    __attribute__((used, section("__DATA,__x86bench"))) static const kernel kd_##name_ = \
        {#name_, group_, what_, k_##name_, n_, features_};                              \
    __attribute__((target(target_))) static uint64_t k_##name_(uint64_t n)

#define NOINLINE __attribute__((noinline))
// Hides a value from the optimizer without costing an instruction.
#define OPAQUE(v) __asm__ volatile("" : "+r"(v))
#define CLOBBER() __asm__ volatile("" ::: "memory")

// Deterministic pseudo-random numbers: the same sequence everywhere.
static inline uint64_t xorshift(uint64_t *s) {
    uint64_t x = *s;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    return *s = x;
}

static inline uint64_t mix(uint64_t h, uint64_t v) {
    h ^= v + 0x9e3779b97f4a7c15ull + (h << 6) + (h >> 2);
    return h;
}

uint64_t hash_bytes(const void *p, size_t len);
// Ends the run with `SKIP <kernel> <reason>`, for a kernel the engine cannot run.
__attribute__((noreturn)) void bench_skip(const char *reason);
// A buffer of `len` bytes, 64-byte aligned, filled from `seed`. Never freed.
void *bench_buffer(size_t len, uint64_t seed);

#endif
