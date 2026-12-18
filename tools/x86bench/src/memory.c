// Ordinary loads and stores. Under a software TSO scheme each one may carry a
// barrier, so these isolate that cost by access pattern; with hardware TSO (Rosetta
// 2) they run at native speed.
#include "harness.h"

#if defined(__x86_64__)
#include <immintrin.h>

// The Roblox buffer-fill loop: 16-byte unaligned load and store per iteration.
KERNEL(mem_copy_sse, "memory", 80000, 0, "64 KiB copy with movups load/store pairs (L1/L2 resident)") {
    enum { LEN = 64 * 1024 };
    uint8_t *src = bench_buffer(LEN, 1), *dst = bench_buffer(LEN, 2);
    for (uint64_t it = 0; it < n; it++) {
        for (size_t i = 0; i < LEN; i += 16)
            _mm_storeu_si128((__m128i *)(dst + i), _mm_loadu_si128((const __m128i *)(src + i)));
        src[it & (LEN - 1)] ^= (uint8_t)it;
        CLOBBER();
    }
    uint64_t h = hash_bytes(dst, LEN);
    free(src);
    free(dst);
    return h;
}
#endif

KERNEL(mem_copy_u64, "memory", 30000, 0, "64 KiB copy, 8-byte loads and stores") {
    enum { LEN = 64 * 1024 };
    uint64_t *src = bench_buffer(LEN, 3), *dst = bench_buffer(LEN, 4);
    for (uint64_t it = 0; it < n; it++) {
        for (size_t i = 0; i < LEN / 8; i++) { dst[i] = src[i]; CLOBBER(); }
        src[it & (LEN / 8 - 1)] += it;
    }
    uint64_t h = hash_bytes(dst, LEN);
    free(src);
    free(dst);
    return h;
}

KERNEL(mem_store_bytes, "memory", 3000, 0, "64 KiB of single-byte stores") {
    enum { LEN = 64 * 1024 };
    uint8_t *dst = bench_buffer(LEN, 5);
    for (uint64_t it = 0; it < n; it++)
        for (size_t i = 0; i < LEN; i++) { dst[i] = (uint8_t)(i + it); CLOBBER(); }
    uint64_t h = hash_bytes(dst, LEN);
    free(dst);
    return h;
}

KERNEL(mem_sum_stream, "memory", 60, 0, "sum of a 16 MiB array (bandwidth-bound loads)") {
    enum { LEN = 16 << 20 };
    uint64_t *v = bench_buffer(LEN, 6), a = 0;
    for (uint64_t it = 0; it < n; it++) {
        for (size_t i = 0; i < LEN / 8; i += 4) { a += v[i] + v[i + 1] + v[i + 2] + v[i + 3]; }
        OPAQUE(a);
    }
    free(v);
    return a;
}

// Dependent loads through a random cycle: latency-bound, so a barrier before
// each load lands directly on the critical path.
KERNEL(mem_pointer_chase, "memory", 50000000, 0, "linked-list walk over a random 256 KiB cycle") {
    enum { NODES = 32768 };
    uint32_t *next = malloc(NODES * 4), *perm = malloc(NODES * 4);
    uint64_t s = 7;
    for (uint32_t i = 0; i < NODES; i++) perm[i] = i;
    for (uint32_t i = NODES - 1; i > 0; i--) {
        uint32_t j = xorshift(&s) % (i + 1), t = perm[i];
        perm[i] = perm[j];
        perm[j] = t;
    }
    for (uint32_t i = 0; i < NODES; i++) next[perm[i]] = perm[(i + 1) % NODES];
    uint32_t p = 0;
    uint64_t a = 0;
    for (uint64_t i = 0; i < n; i++) { p = next[p]; a += p; }
    free(next);
    free(perm);
    return a;
}

// Read-modify-write on memory: `add [mem], 1`, a byte histogram.
KERNEL(mem_histogram, "memory", 800, 0, "byte histogram of 256 KiB (load-add-store on memory)") {
    enum { LEN = 256 * 1024 };
    uint8_t *v = bench_buffer(LEN, 8);
    uint32_t hist[256] = {0};
    for (uint64_t it = 0; it < n; it++) {
        for (size_t i = 0; i < LEN; i++) hist[v[i]]++;
        v[it % LEN]++;
    }
    uint64_t h = hash_bytes(hist, sizeof hist);
    free(v);
    return h;
}

typedef struct { double x, y, z; uint64_t id; float w[4]; } particle;

NOINLINE static particle step(particle p, uint64_t k) {
    p.x += p.w[0]; p.y += p.w[1]; p.z += p.w[2]; p.id ^= k;
    return p;
}

KERNEL(mem_struct_copy, "memory", 10000000, 0, "48-byte structs passed and returned by value") {
    particle p = {1, 2, 3, 4, {0.5f, 0.25f, 0.125f, 1}};
    for (uint64_t i = 0; i < n; i++) p = step(p, i);
    return (uint64_t)(p.x * 3 + p.y * 5 + p.z * 7) ^ p.id;
}

// Unaligned 8-byte loads at every offset, a quarter of them splitting a cache line.
KERNEL(mem_unaligned, "memory", 2000, 0, "8-byte loads at every byte offset of 64 KiB") {
    enum { LEN = 64 * 1024 };
    uint8_t *v = bench_buffer(LEN + 8, 9);
    uint64_t a = 0;
    for (uint64_t it = 0; it < n; it++) {
        for (size_t i = 0; i < LEN; i++) {
            uint64_t x;
            memcpy(&x, v + i, 8);
            a += x >> (it & 7);
        }
        OPAQUE(a);
    }
    free(v);
    return a;
}

// Register pressure beyond 16 GPRs: the compiler spills to the stack, so the
// loop is mostly stack loads and stores.
KERNEL(mem_spills, "memory", 3000000, 0, "loop with ~24 live values, forced stack spills") {
    uint64_t v[24];
    for (int i = 0; i < 24; i++) v[i] = i * 0x1234567ull + 1;
    for (uint64_t it = 0; it < n; it++) {
#define R(i, j, k) v[i] = (v[i] ^ v[j]) + (v[k] >> 3) + it;
        R(0, 23, 5) R(1, 0, 6) R(2, 1, 7) R(3, 2, 8) R(4, 3, 9) R(5, 4, 10) R(6, 5, 11) R(7, 6, 12)
        R(8, 7, 13) R(9, 8, 14) R(10, 9, 15) R(11, 10, 16) R(12, 11, 17) R(13, 12, 18) R(14, 13, 19)
        R(15, 14, 20) R(16, 15, 21) R(17, 16, 22) R(18, 17, 23) R(19, 18, 0) R(20, 19, 1) R(21, 20, 2)
        R(22, 21, 3) R(23, 22, 4)
#undef R
    }
    uint64_t h = 0;
    for (int i = 0; i < 24; i++) h = mix(h, v[i]);
    return h;
}
