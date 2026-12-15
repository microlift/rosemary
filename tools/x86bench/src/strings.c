// x86 string instructions. Compilers and libc use `rep movsb`/`rep stosb` for
// memcpy/memset (ERMS), so their throughput matters well beyond hand-written code.
// FEX turns them into memcpy/memset IR ops; the small-size cases measure setup cost.
#include "harness.h"

#if defined(__x86_64__)
static inline void rep_movsb(void *d, const void *s, size_t n) {
    __asm__ volatile("cld\n rep movsb" : "+D"(d), "+S"(s), "+c"(n) : : "memory", "cc");
}
static inline void rep_movsq(void *d, const void *s, size_t n) {
    __asm__ volatile("cld\n rep movsq" : "+D"(d), "+S"(s), "+c"(n) : : "memory", "cc");
}
static inline void rep_stosb(void *d, uint8_t v, size_t n) {
    __asm__ volatile("cld\n rep stosb" : "+D"(d), "+c"(n) : "a"(v) : "memory", "cc");
}
static inline void rep_stosq(void *d, uint64_t v, size_t n) {
    __asm__ volatile("cld\n rep stosq" : "+D"(d), "+c"(n) : "a"(v) : "memory", "cc");
}

#define COPY_KERNEL(name, len, reps_, op, unit, what)                    \
    KERNEL(name, "strings", reps_, 0, what) {                            \
        uint8_t *src = bench_buffer((len) + 64, 1), *dst = bench_buffer((len) + 64, 2); \
        for (uint64_t i = 0; i < n; i++) {                               \
            op(dst + (i & 7) * (unit), src + (i & 15), (len) / (unit));  \
            CLOBBER();                                                   \
        }                                                                \
        uint64_t h = hash_bytes(dst, (len) + 64);                        \
        free(src);                                                       \
        free(dst);                                                       \
        return h;                                                        \
    }

COPY_KERNEL(rep_movsb_32, 32, 6000000, rep_movsb, 1, "rep movsb, 32 bytes (memcpy setup cost)")
COPY_KERNEL(rep_movsb_4k, 4096, 50000, rep_movsb, 1, "rep movsb, 4 KiB")
COPY_KERNEL(rep_movsq_4k, 4096, 400000, rep_movsq, 8, "rep movsq, 4 KiB")
COPY_KERNEL(rep_movsb_1m, 1 << 20, 200, rep_movsb, 1, "rep movsb, 1 MiB")

KERNEL(rep_stosb_4k, "strings", 50000, 0, "rep stosb, 4 KiB (memset)") {
    uint8_t *dst = bench_buffer(4096 + 64, 3);
    for (uint64_t i = 0; i < n; i++) { rep_stosb(dst + (i & 31), (uint8_t)i, 4096); CLOBBER(); }
    uint64_t h = hash_bytes(dst, 4096 + 64);
    free(dst);
    return h;
}

KERNEL(rep_stosq_64k, "strings", 30000, 0, "rep stosq, 64 KiB") {
    uint8_t *dst = bench_buffer(65536 + 64, 4);
    for (uint64_t i = 0; i < n; i++) { rep_stosq(dst + (i & 7) * 8, i, 65536 / 8); CLOBBER(); }
    uint64_t h = hash_bytes(dst, 65536 + 64);
    free(dst);
    return h;
}

// memmove's overlapping case: the direction flag set, copying downwards.
KERNEL(rep_movsb_backward, "strings", 50000, 0, "std; rep movsb, 4 KiB overlapping copy downwards") {
    uint8_t *buf = bench_buffer(8192, 5);
    for (uint64_t i = 0; i < n; i++) {
        uint8_t *d = buf + 4096 + 63 + (i & 7), *s = buf + 4096 + 31;
        size_t c = 4096;
        __asm__ volatile("std\n rep movsb\n cld" : "+D"(d), "+S"(s), "+c"(c) : : "memory", "cc");
    }
    uint64_t h = hash_bytes(buf, 8192);
    free(buf);
    return h;
}

KERNEL(repe_cmpsb, "strings", 50000, 0, "repe cmpsb over two equal 4 KiB buffers") {
    uint8_t *a = bench_buffer(4096, 6), *b = malloc(4096);
    memcpy(b, a, 4096);
    uint64_t r = 0;
    for (uint64_t i = 0; i < n; i++) {
        const uint8_t *x = a, *y = b;
        size_t c = 4096;
        b[4095] = (uint8_t)(a[4095] + (i & 1));
        __asm__ volatile("cld\n repe cmpsb" : "+D"(x), "+S"(y), "+c"(c) : : "memory", "cc");
        r += c + (uint64_t)(x - a);
    }
    free(a);
    free(b);
    return r;
}

KERNEL(repne_scasb, "strings", 50000, 0, "repne scasb: strlen of a 4 KiB string") {
    uint8_t *s = malloc(4097);
    for (int i = 0; i < 4096; i++) s[i] = (uint8_t)(i % 250 + 1);
    s[4096] = 0;
    uint64_t r = 0;
    for (uint64_t i = 0; i < n; i++) {
        const uint8_t *p = s + (i & 15);
        size_t c = ~(size_t)0;
        __asm__ volatile("cld\n repne scasb" : "+D"(p), "+c"(c) : "a"(0) : "memory", "cc");
        r += ~c - 1;
    }
    free(s);
    return r;
}

KERNEL(lodsb_stosb_loop, "strings", 20000, 0, "lodsb/stosb byte loop without rep (4 KiB)") {
    uint8_t *src = bench_buffer(4096, 7), *dst = malloc(4096);
    for (uint64_t i = 0; i < n; i++) {
        const uint8_t *s = src;
        uint8_t *d = dst;
        size_t c = 4096;
        __asm__ volatile("cld\n 1: lodsb\n xor %%dl, %%al\n stosb\n dec %%rcx\n jnz 1b"
                         : "+S"(s), "+D"(d), "+c"(c)
                         : "d"((uint32_t)i)
                         : "rax", "memory", "cc");
    }
    uint64_t h = hash_bytes(dst, 4096);
    free(src);
    free(dst);
    return h;
}
#endif

// What a compiler and libc do with memcpy/memset of known and unknown sizes.
KERNEL(libc_memcpy_mixed, "strings", 3000000, 0, "memcpy/memset of 8-512 byte sizes through libc") {
    uint8_t *src = bench_buffer(1024, 8), *dst = bench_buffer(1024, 9);
    void *(*volatile cpy)(void *, const void *, size_t) = memcpy;
    void *(*volatile set)(void *, int, size_t) = memset;
    uint64_t s = 3;
    for (uint64_t i = 0; i < n; i++) {
        size_t len = 8 + (xorshift(&s) & 504);
        cpy(dst + (i & 63), src + (i & 127), len);
        set(dst + 512 + (i & 31), (int)i, len / 2);
    }
    uint64_t h = hash_bytes(dst, 1024);
    free(src);
    free(dst);
    return h;
}
