// Integer instructions with no single AArch64 equivalent, or with x86-only edge
// cases (division faults, partial registers, bit scans of zero).
#include "harness.h"

#if defined(__x86_64__)
// `div` with RDX = 0 and a small dividend: FEX narrows this to one udiv.
KERNEL(int_div64, "integer", 20000000, 0, "64-bit unsigned div with rdx = 0") {
    uint64_t a = 0, s = 1;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t x = xorshift(&s), d = (x >> 40) | 1, q, r;
        __asm__("xor %%edx, %%edx\n divq %[d]" : "=a"(q), "=&d"(r) : "a"(x), [d] "r"(d) : "cc");
        a += q ^ r;
    }
    return a;
}

// A real 128/64 divide (RDX nonzero), as in bignum and fixed-point code.
KERNEL(int_div128, "integer", 800000, 0, "128/64-bit div with a nonzero rdx") {
    uint64_t a = 0, s = 2;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t x = xorshift(&s), d = x | (1ull << 63), hi = (x >> 7) % d, q, r;
        __asm__("divq %[d]" : "=a"(q), "=d"(r) : "a"(x * 3), "d"(hi), [d] "r"(d) : "cc");
        a += q ^ r;
    }
    return a;
}

KERNEL(int_idiv32, "integer", 20000000, 0, "32-bit signed idiv (cdq)") {
    int32_t a = 0;
    uint64_t s = 3;
    for (uint64_t i = 0; i < n; i++) {
        int32_t x = (int32_t)xorshift(&s), d = (int32_t)(i % 1000) - 500;
        if (!d) d = 7;
        a += x / d + x % d;
        OPAQUE(a);
    }
    return (uint64_t)(uint32_t)a;
}

KERNEL(int_mul128, "integer", 30000000, 0, "64x64->128 mul (mul/imul rdx:rax), wyhash-style mixing") {
    uint64_t a = 0x1234, s = 4;
    for (uint64_t i = 0; i < n; i++) {
        __uint128_t p = (__uint128_t)(a ^ xorshift(&s)) * 0xa0761d6478bd642full;
        __int128 q = (__int128)(int64_t)a * (int64_t)(i | 1);
        a = (uint64_t)p ^ (uint64_t)(p >> 64) ^ (uint64_t)(q >> 64);
    }
    return a;
}

// bsf/bsr leave the destination unchanged on zero input (and set ZF); tzcnt and
// lzcnt return the width. Real code relies on both.
KERNEL(int_bitscan, "integer", 30000000, 0, "bsf/bsr including zero inputs (ZF and kept destination)") {
    uint64_t a = 0, s = 5;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t x = xorshift(&s) & ((i & 7) ? ~0ull : 0), f = 99, r = 77;
        __asm__("bsf %[x], %[f]\n jnz 1f\n add $1000, %[f]\n 1:\n bsr %[x], %[r]" : [f] "+r"(f), [r] "+r"(r) : [x] "r"(x) : "cc");
        a += f * 3 + r;
    }
    return a;
}

KERNEL(int_lzcnt_tzcnt, "integer", 30000000, F_LZCNT | F_BMI1, "lzcnt/tzcnt/blsr/andn (BMI1, ABM)") {
    uint64_t a = 0, s = 6;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t x = xorshift(&s) >> (i & 63), l, t, b, c;
        __asm__("lzcnt %[x], %[l]\n tzcnt %[x], %[t]\n blsr %[x], %[b]\n andn %[x], %[l], %[c]"
                : [l] "=&r"(l), [t] "=&r"(t), [b] "=&r"(b), [c] "=&r"(c)
                : [x] "r"(x)
                : "cc");
        a += l + t * 7 + (b ^ c);
    }
    return a;
}

KERNEL(int_popcnt, "integer", 30000000, F_POPCNT, "popcnt") {
    uint64_t a = 0, s = 7;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t x = xorshift(&s), c;
        __asm__("popcnt %[x], %[c]" : [c] "=r"(c) : [x] "r"(x) : "cc");
        a += c;
    }
    return a;
}

KERNEL(int_bmi2, "integer", 20000000, F_BMI2, "pdep/pext/shlx/rorx/mulx (BMI2)") {
    uint64_t a = 0, s = 8;
    for (uint64_t i = 0; i < n; i++) {
        uint64_t x = xorshift(&s), m = 0x0f0f00ff33550a01ull ^ i, d, e, sh, ro, lo, hi;
        __asm__("pdep %[m], %[x], %[d]\n pext %[m], %[x], %[e]\n shlx %[m], %[x], %[sh]\n rorx $13, %[x], %[ro]\n"
                "mov %[x], %%rdx\n mulx %[m], %[lo], %[hi]"
                : [d] "=&r"(d), [e] "=&r"(e), [sh] "=&r"(sh), [ro] "=&r"(ro), [lo] "=&r"(lo), [hi] "=&r"(hi)
                : [x] "r"(x), [m] "r"(m)
                : "rdx");
        a += d ^ e ^ sh ^ ro ^ lo ^ hi;
    }
    return a;
}

KERNEL(int_shld_shrd, "integer", 30000000, 0, "shld/shrd 128-bit shifts by cl and immediate") {
    uint64_t lo = 0x0123456789abcdefull, hi = 0xfedcba9876543210ull;
    for (uint64_t i = 0; i < n; i++) {
        uint8_t c = (uint8_t)(i & 63);
        __asm__("shld %%cl, %[lo], %[hi]\n shrd $7, %[hi], %[lo]\n xor %[i], %[lo]" : [lo] "+r"(lo), [hi] "+r"(hi) : "c"(c), [i] "r"(i) : "cc");
    }
    return lo ^ hi;
}

// bt/bts with a register bit offset into memory can address far outside the
// operand: base + (offset >> 3), a corner a naive translation gets wrong.
KERNEL(int_bit_array, "integer", 6000, 0, "bts/btr/bt on a 64 KiB bitmap with register offsets") {
    uint64_t *bits = calloc(8192, 8), s = 9, a = 0;
    for (uint64_t it = 0; it < n; it++)
        for (int k = 0; k < 4096; k++) {
            uint64_t idx = xorshift(&s) & (65536 * 8 - 1);
            uint8_t was;
            __asm__ volatile("bts %[i], (%[b])\n setc %[w]" : [w] "=q"(was) : [i] "r"(idx), [b] "r"(bits) : "memory", "cc");
            a += was;
            idx = (idx * 7) & (65536 * 8 - 1);
            __asm__ volatile("btr %[i], (%[b])\n adc $0, %[a]" : [a] "+r"(a) : [i] "r"(idx), [b] "r"(bits) : "memory", "cc");
        }
    uint64_t h = mix(a, hash_bytes(bits, 65536));
    free(bits);
    return h;
}

// 8- and 16-bit arithmetic, `ah`-style high-byte registers and merges into wider
// registers: 32-bit-era and compiler-generated byte code.
KERNEL(int_partial_regs, "integer", 30000000, 0, "8/16-bit ops, ah/bh writes, partial-register merges") {
    uint64_t a = 0x1122334455667788ull, b = 0x99aabbccddeeff00ull;
    for (uint64_t i = 0; i < n; i++) {
        __asm__("mov %%al, %%bh\n add %%bl, %%ah\n adc $1, %%al\n xchg %%ah, %%al\n add %%bx, %%ax\n"
                "movzbl %%bh, %%ecx\n shl $8, %%cx\n or %%cx, %%bx\n rol $3, %%bl\n inc %%rax\n"
                : "+a"(a), "+b"(b)
                :
                : "rcx", "cc");
    }
    return a ^ b;
}

KERNEL(int_bswap_rotate, "integer", 30000000, 0, "bswap and rotates (hash mixing)") {
    uint64_t h = 0x9e3779b97f4a7c15ull;
    for (uint64_t i = 0; i < n; i++) {
        h = __builtin_bswap64(h ^ i);
        h = (h << 23 | h >> 41) * 0x2127599bf4325c37ull;
        h ^= (uint64_t)__builtin_bswap32((uint32_t)h) << 7;
    }
    return h;
}
#endif

// Portable: compiler-chosen lea/imul/shift address arithmetic and table lookups.
KERNEL(int_crc32_table, "integer", 300, 0, "table-driven CRC-32 over 64 KiB (byte loads, shifts, xor)") {
    static uint32_t table[256];
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = i;
        for (int k = 0; k < 8; k++) c = c & 1 ? 0xedb88320u ^ (c >> 1) : c >> 1;
        table[i] = c;
    }
    uint8_t *v = bench_buffer(65536, 10);
    uint32_t crc = ~0u;
    for (uint64_t it = 0; it < n; it++) {
        for (int i = 0; i < 65536; i++) crc = table[(crc ^ v[i]) & 0xff] ^ (crc >> 8);
        v[it & 65535]++;
    }
    free(v);
    return ~crc;
}

KERNEL(int_xxh64, "integer", 20000, 0, "xxHash64-style mixing over 64 KiB (mul/rotate/xor)") {
    const uint64_t p1 = 0x9E3779B185EBCA87ull, p2 = 0xC2B2AE3D27D4EB4Full;
    uint8_t *v = bench_buffer(65536, 11);
    uint64_t h = 0;
    for (uint64_t it = 0; it < n; it++) {
        uint64_t acc[4] = {p1 + p2, p2, 0, (uint64_t)0 - p1};
        for (int i = 0; i < 65536; i += 32)
            for (int l = 0; l < 4; l++) {
                uint64_t x;
                memcpy(&x, v + i + l * 8, 8);
                acc[l] += x * p2;
                acc[l] = (acc[l] << 31 | acc[l] >> 33) * p1;
            }
        h ^= acc[0] + (acc[1] << 7) + (acc[2] << 12) + (acc[3] << 18);
        v[it & 65535]++;
    }
    free(v);
    return h;
}
