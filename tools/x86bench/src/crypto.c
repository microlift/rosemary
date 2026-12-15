// Cryptography: software SHA-256 (integer rotates), and the x86 extensions
// AES-NI, PCLMULQDQ, SHA-NI and SSE4.2 CRC32, which have ARMv8 counterparts with
// different shapes (AESE/AESMC split the round differently, for one).
#include "harness.h"

static const uint32_t K256[64] = {
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
    0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
    0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
    0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
    0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
    0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2};

#define ROR(x, n) ((x) >> (n) | (x) << (32 - (n)))

static void sha256_block(uint32_t st[8], const uint8_t *p) {
    uint32_t w[64];
    for (int i = 0; i < 16; i++) w[i] = (uint32_t)p[4 * i] << 24 | p[4 * i + 1] << 16 | p[4 * i + 2] << 8 | p[4 * i + 3];
    for (int i = 16; i < 64; i++) {
        uint32_t s0 = ROR(w[i - 15], 7) ^ ROR(w[i - 15], 18) ^ (w[i - 15] >> 3);
        uint32_t s1 = ROR(w[i - 2], 17) ^ ROR(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint32_t a = st[0], b = st[1], c = st[2], d = st[3], e = st[4], f = st[5], g = st[6], h = st[7];
    for (int i = 0; i < 64; i++) {
        uint32_t t1 = h + (ROR(e, 6) ^ ROR(e, 11) ^ ROR(e, 25)) + ((e & f) ^ (~e & g)) + K256[i] + w[i];
        uint32_t t2 = (ROR(a, 2) ^ ROR(a, 13) ^ ROR(a, 22)) + ((a & b) ^ (a & c) ^ (b & c));
        h = g; g = f; f = e; e = d + t1; d = c; c = b; b = a; a = t1 + t2;
    }
    st[0] += a; st[1] += b; st[2] += c; st[3] += d; st[4] += e; st[5] += f; st[6] += g; st[7] += h;
}

KERNEL(crypto_sha256_sw, "crypto", 200, 0, "software SHA-256 over 64 KiB") {
    uint8_t *v = bench_buffer(65536, 21);
    uint32_t st[8] = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19};
    for (uint64_t it = 0; it < n; it++)
        for (int i = 0; i < 65536; i += 64) sha256_block(st, v + i);
    free(v);
    return hash_bytes(st, sizeof st);
}

#if defined(__x86_64__)
#include <immintrin.h>

__attribute__((target("aes"))) static __m128i aes_encrypt(__m128i b, const __m128i *k) {
    b = _mm_xor_si128(b, k[0]);
    for (int r = 1; r < 10; r++) b = _mm_aesenc_si128(b, k[r]);
    return _mm_aesenclast_si128(b, k[10]);
}

__attribute__((target("aes"))) static uint64_t aes_ctr(uint64_t n) {
    __m128i k[11];
    for (int i = 0; i < 11; i++) k[i] = _mm_set_epi64x(0x0123456789abcdefll * (i + 1), 0x0f1e2d3c4b5a6978ll ^ i);
    __m128i acc = _mm_setzero_si128();
    for (uint64_t i = 0; i < n; i++) acc = _mm_xor_si128(acc, aes_encrypt(_mm_set_epi64x(0, (long long)i), k));
    return (uint64_t)_mm_cvtsi128_si64(acc) ^ (uint64_t)_mm_extract_epi64(acc, 1);
}

KERNEL(crypto_aesni, "crypto", 40000000, F_AES | F_SSE41, "AES-128 CTR blocks with aesenc/aesenclast") {
    return aes_ctr(n);
}

__attribute__((target("pclmul,sse4.1"))) static uint64_t clmul_loop(uint64_t n) {
    __m128i h = _mm_set_epi64x(0x66e94bd4ef8a2c3bll, 0x884cfa59ca342b2ell), x = _mm_set_epi64x(1, 2);
    for (uint64_t i = 0; i < n; i++) {
        __m128i lo = _mm_clmulepi64_si128(x, h, 0x00), hi = _mm_clmulepi64_si128(x, h, 0x11);
        __m128i mid = _mm_xor_si128(_mm_clmulepi64_si128(x, h, 0x01), _mm_clmulepi64_si128(x, h, 0x10));
        x = _mm_xor_si128(_mm_xor_si128(lo, hi), _mm_add_epi64(mid, _mm_set_epi64x(0, (long long)i)));
    }
    return (uint64_t)_mm_cvtsi128_si64(x) ^ (uint64_t)_mm_extract_epi64(x, 1);
}

KERNEL(crypto_pclmul, "crypto", 20000000, F_PCLMUL | F_SSE41, "carry-less multiply, GHASH-style (pclmulqdq)") {
    return clmul_loop(n);
}

__attribute__((target("sha,sse4.1"))) static void sha256_ni_block(__m128i *s0, __m128i *s1, const __m128i *msg) {
    __m128i a = *s0, b = *s1, m;
    for (int i = 0; i < 16; i++) {
        m = _mm_add_epi32(msg[i & 3], _mm_loadu_si128((const __m128i *)&K256[(i * 4) & 63]));
        b = _mm_sha256rnds2_epu32(b, a, m);
        m = _mm_shuffle_epi32(m, 0x0e);
        a = _mm_sha256rnds2_epu32(a, b, m);
    }
    *s0 = _mm_add_epi32(*s0, a);
    *s1 = _mm_add_epi32(*s1, b);
}

KERNEL(crypto_sha_ni, "crypto", 2000000, F_SHA | F_SSE41, "sha256rnds2 + pshufd pairs (the OpenSSL idiom FEX fuses)") {
    __m128i s0 = _mm_set_epi32(1, 2, 3, 4), s1 = _mm_set_epi32(5, 6, 7, 8), msg[4];
    for (int i = 0; i < 4; i++) msg[i] = _mm_set_epi32(i, i * 3, i * 5, i * 7);
    for (uint64_t i = 0; i < n; i++) { sha256_ni_block(&s0, &s1, msg); msg[i & 3] = _mm_add_epi32(msg[i & 3], s0); }
    return hash_bytes(&s0, 16) ^ hash_bytes(&s1, 16);
}

__attribute__((target("sse4.2"))) static uint64_t crc32c(const uint8_t *p, size_t len, uint64_t crc) {
    for (size_t i = 0; i < len; i += 8) {
        uint64_t x;
        memcpy(&x, p + i, 8);
        crc = _mm_crc32_u64(crc, x);
    }
    return crc;
}

KERNEL(crypto_crc32c, "crypto", 8000, F_SSE42, "SSE4.2 crc32q over 64 KiB") {
    uint8_t *v = bench_buffer(65536, 22);
    uint64_t c = ~0ull;
    for (uint64_t it = 0; it < n; it++) { c = crc32c(v, 65536, c); v[it & 65535]++; }
    free(v);
    return c;
}
#endif
