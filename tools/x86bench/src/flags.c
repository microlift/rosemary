// Guest flags: the costs FEX and Rosetta 2 attack with NZCV, FlagM and lazy flags.
//
// Written in assembly where the exact instruction matters, so the compiler's choice
// cannot change what is measured.
#include "harness.h"

#if defined(__x86_64__)
#define LIMBS 16

// a += b over 1024-bit numbers: an `adc` chain whose CF crosses `inc`/`dec` (which
// keep CF), the GMP `mpn_add_n` shape.
static uint64_t add_n(uint64_t *a, const uint64_t *b, uint64_t limbs) {
    uint64_t carry, idx = 0, cnt = limbs;
    __asm__ volatile(
        "clc\n"
        "1: mov (%[b],%[i],8), %%rax\n"
        "adc %%rax, (%[a],%[i],8)\n"
        "inc %[i]\n"
        "dec %[c]\n"
        "jnz 1b\n"
        "setc %b[carry]\n movzbq %b[carry], %[carry]\n"
        : [carry] "=&r"(carry), [i] "+r"(idx), [c] "+r"(cnt)
        : [a] "r"(a), [b] "r"(b)
        : "rax", "cc", "memory");
    return carry;
}

static uint64_t sub_n(uint64_t *a, const uint64_t *b, uint64_t limbs) {
    uint64_t borrow, idx = 0, cnt = limbs;
    __asm__ volatile(
        "clc\n"
        "1: mov (%[b],%[i],8), %%rax\n"
        "sbb %%rax, (%[a],%[i],8)\n"
        "lea 1(%[i]), %[i]\n"
        "dec %[c]\n"
        "jnz 1b\n"
        "sbb %[bw], %[bw]\n neg %[bw]\n"
        : [bw] "=&r"(borrow), [i] "+r"(idx), [c] "+r"(cnt)
        : [a] "r"(a), [b] "r"(b)
        : "rax", "cc", "memory");
    return borrow;
}

KERNEL(flags_adc_chain, "flags", 1500000, 0, "1024-bit add/sub with adc/sbb carried across inc/dec") {
    uint64_t a[LIMBS], b[LIMBS], s = 11, c = 0;
    for (int i = 0; i < LIMBS; i++) { a[i] = xorshift(&s); b[i] = xorshift(&s); }
    for (uint64_t i = 0; i < n; i++) {
        c += add_n(a, b, LIMBS);
        c += sub_n(b, a, LIMBS);
    }
    return mix(c, hash_bytes(a, sizeof a) ^ hash_bytes(b, sizeof b));
}

// 64x64->128 schoolbook multiply-accumulate: `mul` then `add`/`adc` into the
// result, the inner loop of every bignum library.
KERNEL(flags_mul_adc, "flags", 400000, 0, "bignum multiply: mul + add/adc accumulate (16x16 limbs)") {
    uint64_t a[LIMBS], b[LIMBS], r[2 * LIMBS], s = 13;
    for (int i = 0; i < LIMBS; i++) { a[i] = xorshift(&s); b[i] = xorshift(&s); }
    uint64_t h = 0;
    for (uint64_t it = 0; it < n; it++) {
        for (int i = 0; i < 2 * LIMBS; i++) r[i] = 0;
        for (int i = 0; i < LIMBS; i++) {
            uint64_t carry = 0, bi = b[i] ^ it;
            for (int j = 0; j < LIMBS; j++) {
                uint64_t lo, hi;
                __asm__("mulq %[m]\n" : "=a"(lo), "=d"(hi) : "a"(a[j]), [m] "r"(bi) : "cc");
                __asm__("add %[c], %[lo]\n adc $0, %[hi]\n add %[lo], %[r]\n adc $0, %[hi]\n"
                        : [lo] "+r"(lo), [hi] "+r"(hi), [r] "+m"(r[i + j])
                        : [c] "r"(carry)
                        : "cc");
                carry = hi;
            }
            r[i + LIMBS] = carry;
        }
        h = mix(h, r[it & (2 * LIMBS - 1)]);
    }
    return h;
}

// PF is the flag NZCV cannot hold. `jp`/`setp` after integer ops (old checksum
// code) and after `ucomisd` (every `x == y` on doubles) both read it.
KERNEL(flags_parity, "flags", 20000000, 0, "integer parity via test + setnp/jp (reads PF)") {
    uint64_t a = 0, s = 41;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t x = xorshift(&s), even;
        __asm__("test %b[x], %b[x]\n setnp %b[e]\n movzbq %b[e], %[e]\n" : [e] "=&r"(even) : [x] "r"(x) : "cc");
        a += even;
        __asm__("xor %%eax, %%eax\n add %[x], %%rax\n jp 1f\n add $5, %[a]\n 1:\n" : [a] "+r"(a) : [x] "r"(x >> 8) : "rax", "cc");
    }
    return a;
}

// `lahf` and `pushf` read every flag at once, AF and PF included, which NZCV
// cannot hold; `sahf` and `popf` write them all.
KERNEL(flags_lahf_pushf, "flags", 4000000, 0, "lahf/sahf and pushfq/popfq round trips (all six flags)") {
    uint64_t a = 0, s = 3;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t x = xorshift(&s), y = x >> 32, fl, ah;
        __asm__ volatile("add %[y], %[x]\n lahf\n movzbl %%ah, %k[ah]\n sahf\n adc $0, %[x]\n"
                         "pushfq\n pop %[fl]\n"
                         : [x] "+r"(x), [fl] "=r"(fl), [ah] "=&Q"(ah)
                         : [y] "r"(y)
                         : "rax", "cc");
        a += (fl & 0x8d5) + ah + x;
        __asm__ volatile("push %[v]\n popfq\n setc %b[c]\n" : [c] "=q"(x) : [v] "r"((a & 0x8d5) | 2) : "cc");
        a += x & 1;
    }
    return a;
}

// Branch-free selection: setcc and cmov fed straight from a compare.
KERNEL(flags_setcc_cmov, "flags", 40000, 0, "branchless clamp/abs/min over 4096 int32 (cmov, setcc)") {
    int32_t *v = bench_buffer(4096 * 4, 17);
    uint64_t a = 0;
    for (uint64_t it = 0; it < n; it++) {
        for (int i = 0; i < 4096; i++) {
            int32_t x = v[i] + (int32_t)it, lo = -1000000, hi = 1000000;
            int32_t c = x < lo ? lo : x > hi ? hi : x;
            int32_t ab = x < 0 ? -x : x;
            a += (uint32_t)c + (uint32_t)ab + (x > c) + (x == ab);
        }
        OPAQUE(a);
    }
    free(v);
    return a;
}

// Shifts and rotates by a register count: a zero count must leave every flag
// alone, so the translator cannot simply recompute them. Only flags x86 defines
// are read: OF after a rotate is defined for a count of 1 alone, and `test`
// fixes CF before a zero-count shift can pass it through.
KERNEL(flags_shift_cl, "flags", 8000000, 0, "shl/shr/rol/rcl by cl, then branch on CF (and OF of a 1-bit rotate)") {
    uint64_t a = 1, s = 21;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t x = xorshift(&s), c = x & 63;
        __asm__("test %[x], %[x]\n shl %%cl, %[a]\n jnc 1f\n inc %[a]\n 1:\n"
                "rol %%cl, %[x]\n jnc 2f\n xor %[x], %[a]\n 2:\n"
                "rol $1, %[x]\n jno 3f\n add $3, %[a]\n 3:\n"
                "shr $1, %[x]\n rcl %%cl, %[a]\n add %[x], %[a]\n"
                : [a] "+r"(a), [x] "+r"(x)
                : "c"(c)
                : "cc");
    }
    return a;
}

// Flags written in one region and read in the next: the comparison and its
// consumer sit on opposite sides of an unconditional jump to a far-away label.
KERNEL(flags_cross_block, "flags", 100000000, 0, "cmp, jmp to a distant block, then jcc on the old flags") {
    uint64_t a = 0, i = 0;
    __asm__ volatile(
        "1:\n mov %[i], %%rax\n and $7, %%rax\n cmp $3, %%rax\n jmp 4f\n"
        ".p2align 12\n"
        "4: jbe 2f\n add $7, %[a]\n jmp 3f\n"
        "2: sub $1, %[a]\n"
        "3: inc %[i]\n cmp %[n], %[i]\n jb 1b\n"
        : [a] "+r"(a), [i] "+r"(i)
        : [n] "r"(n)
        : "rax", "cc");
    return a;
}
#endif

// Portable: the compiler's own flag use in a checksum loop.
KERNEL(flags_overflow_checks, "flags", 30000000, 0, "checked add/mul (__builtin_*_overflow: jo/seto)") {
    int64_t a = 1, s2 = 0;
    uint64_t s = 9, over = 0;
    for (uint64_t i = 0; i < n; i++) {
        int64_t x = (int64_t)xorshift(&s), r;
        if (__builtin_add_overflow(a, x, &r)) over++; else a = r;
        if (__builtin_mul_overflow((int32_t)a, (int32_t)x, (int32_t *)&s2)) over++;
        a ^= s2;
    }
    return (uint64_t)a ^ over;
}
